//! Tree construction of the WHATWG HTML standard (section 13.2.6) and the
//! incremental [`HtmlParser`] that drives it.
//!
//! The parser takes input in chunks, builds the tree as far as the input
//! reaches and pauses after each `</script>` so the caller can run the script,
//! which may insert more input at the cursor (`document.write`).

use crate::node::{is_form_associated, AttrNamespace, ElementData, Namespace, NodeId, QuirksMode, ShadowMode};
use crate::tokenizer::{Doctype, State, Tag, Token, Tokenizer};
use crate::tree::Dom;

use Namespace::{Html, MathMl, Svg};

/// Open elements beyond this depth attach to their parent's parent, so the
/// tree stays this shallow however deep the markup nests, as browsers bound
/// their trees. No element is dropped; code that recurses over the tree can
/// rely on the bound.
pub const MAX_TREE_DEPTH: usize = 512;

/// What [`HtmlParser::step`] stopped for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseStep {
    /// All input so far is parsed; feed more or declare the end.
    NeedInput,
    /// A `script` element was closed. Run it, then step again.
    ExecuteScript(NodeId),
    /// The end of the input is parsed; the tree is complete.
    Done,
}

/// The insertion modes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Initial,
    BeforeHtml,
    BeforeHead,
    InHead,
    InHeadNoscript,
    AfterHead,
    InBody,
    Text,
    InTable,
    InTableText,
    InCaption,
    InColumnGroup,
    InTableBody,
    InRow,
    InCell,
    InSelect,
    InSelectInTable,
    InTemplate,
    AfterBody,
    InFrameset,
    AfterFrameset,
    AfterAfterBody,
    AfterAfterFrameset,
}

/// The result of handling one token in one mode.
enum Step {
    Done,
    /// Handle the token again in the mode that is now current.
    Reprocess(Token),
    /// A script element is ready to run.
    Script(NodeId),
}

/// An entry of the list of active formatting elements.
#[derive(Debug)]
enum FormatEntry {
    Marker,
    Element(NodeId, Tag),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    Default,
    ListItem,
    Button,
    Table,
    Select,
}

const HEADINGS: [&str; 6] = ["h1", "h2", "h3", "h4", "h5", "h6"];
const TABLE_SECTIONS: [&str; 3] = ["tbody", "tfoot", "thead"];

fn is_html(d: &Dom, node: NodeId, tag: &str) -> bool {
    d.is_element(node, Html, tag)
}

fn is_html_any(d: &Dom, node: NodeId, tags: &[&str]) -> bool {
    d.element_data(node).is_some_and(|e| e.ns == Html && tags.contains(&e.tag.as_str()))
}

fn is_scope_boundary(e: &ElementData, scope: Scope) -> bool {
    let tag = e.tag.as_str();
    match scope {
        Scope::Table => e.ns == Html && matches!(tag, "html" | "table" | "template"),
        Scope::Select => !(e.ns == Html && matches!(tag, "optgroup" | "option")),
        _ => match e.ns {
            Html => {
                matches!(
                    tag,
                    "applet" | "caption" | "html" | "table" | "td" | "th" | "marquee" | "object" | "template"
                ) || (scope == Scope::ListItem && matches!(tag, "ol" | "ul"))
                    || (scope == Scope::Button && tag == "button")
            }
            MathMl => matches!(tag, "mi" | "mo" | "mn" | "ms" | "mtext" | "annotation-xml"),
            Svg => matches!(tag, "foreignObject" | "desc" | "title"),
        },
    }
}

/// The "special" category of the standard.
fn is_special(e: &ElementData) -> bool {
    let tag = e.tag.as_str();
    match e.ns {
        Html => matches!(
            tag,
            "address" | "applet" | "area" | "article" | "aside" | "base" | "basefont" | "bgsound"
                | "blockquote" | "body" | "br" | "button" | "caption" | "center" | "col" | "colgroup"
                | "dd" | "details" | "dir" | "div" | "dl" | "dt" | "embed" | "fieldset" | "figcaption"
                | "figure" | "footer" | "form" | "frame" | "frameset" | "h1" | "h2" | "h3" | "h4"
                | "h5" | "h6" | "head" | "header" | "hgroup" | "hr" | "html" | "iframe" | "img"
                | "input" | "keygen" | "li" | "link" | "listing" | "main" | "marquee" | "menu"
                | "meta" | "nav" | "noembed" | "noframes" | "noscript" | "object" | "ol" | "p"
                | "param" | "plaintext" | "pre" | "script" | "search" | "section" | "select"
                | "source" | "style" | "summary" | "table" | "tbody" | "td" | "template"
                | "textarea" | "tfoot" | "th" | "thead" | "title" | "tr" | "track" | "ul" | "wbr"
                | "xmp"
        ),
        MathMl => matches!(tag, "mi" | "mo" | "mn" | "ms" | "mtext" | "annotation-xml"),
        Svg => matches!(tag, "foreignObject" | "desc" | "title"),
    }
}

fn is_mathml_text_integration_point(e: &ElementData) -> bool {
    e.ns == MathMl && matches!(e.tag.as_str(), "mi" | "mo" | "mn" | "ms" | "mtext")
}

fn is_html_integration_point(e: &ElementData) -> bool {
    match e.ns {
        Svg => matches!(e.tag.as_str(), "foreignObject" | "desc" | "title"),
        MathMl => {
            e.tag == "annotation-xml"
                && e.attr("encoding").is_some_and(|v| {
                    v.eq_ignore_ascii_case("text/html") || v.eq_ignore_ascii_case("application/xhtml+xml")
                })
        }
        Html => false,
    }
}

/// A start tag that ends foreign content and returns to HTML.
fn is_foreign_breakout(tag: &Tag) -> bool {
    match tag.name.as_str() {
        "b" | "big" | "blockquote" | "body" | "br" | "center" | "code" | "dd" | "div" | "dl" | "dt"
        | "em" | "embed" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "head" | "hr" | "i" | "img"
        | "li" | "listing" | "menu" | "meta" | "nobr" | "ol" | "p" | "pre" | "ruby" | "s" | "small"
        | "span" | "strong" | "strike" | "sub" | "sup" | "table" | "tt" | "u" | "ul" | "var" => true,
        "font" => tag.attrs.iter().any(|(n, _)| matches!(n.as_str(), "color" | "face" | "size")),
        _ => false,
    }
}

/// The mixed-case form of an SVG element name the tokenizer lowercased.
fn svg_tag_name(lower: &str) -> Option<&'static str> {
    Some(match lower {
        "altglyph" => "altGlyph",
        "altglyphdef" => "altGlyphDef",
        "altglyphitem" => "altGlyphItem",
        "animatecolor" => "animateColor",
        "animatemotion" => "animateMotion",
        "animatetransform" => "animateTransform",
        "clippath" => "clipPath",
        "feblend" => "feBlend",
        "fecolormatrix" => "feColorMatrix",
        "fecomponenttransfer" => "feComponentTransfer",
        "fecomposite" => "feComposite",
        "feconvolvematrix" => "feConvolveMatrix",
        "fediffuselighting" => "feDiffuseLighting",
        "fedisplacementmap" => "feDisplacementMap",
        "fedistantlight" => "feDistantLight",
        "fedropshadow" => "feDropShadow",
        "feflood" => "feFlood",
        "fefunca" => "feFuncA",
        "fefuncb" => "feFuncB",
        "fefuncg" => "feFuncG",
        "fefuncr" => "feFuncR",
        "fegaussianblur" => "feGaussianBlur",
        "feimage" => "feImage",
        "femerge" => "feMerge",
        "femergenode" => "feMergeNode",
        "femorphology" => "feMorphology",
        "feoffset" => "feOffset",
        "fepointlight" => "fePointLight",
        "fespecularlighting" => "feSpecularLighting",
        "fespotlight" => "feSpotLight",
        "fetile" => "feTile",
        "feturbulence" => "feTurbulence",
        "foreignobject" => "foreignObject",
        "glyphref" => "glyphRef",
        "lineargradient" => "linearGradient",
        "radialgradient" => "radialGradient",
        "textpath" => "textPath",
        _ => return None,
    })
}

/// The mixed-case form of an SVG attribute name the tokenizer lowercased.
fn svg_attr_name(lower: &str) -> Option<&'static str> {
    Some(match lower {
        "attributename" => "attributeName",
        "attributetype" => "attributeType",
        "basefrequency" => "baseFrequency",
        "baseprofile" => "baseProfile",
        "calcmode" => "calcMode",
        "clippathunits" => "clipPathUnits",
        "diffuseconstant" => "diffuseConstant",
        "edgemode" => "edgeMode",
        "filterunits" => "filterUnits",
        "glyphref" => "glyphRef",
        "gradienttransform" => "gradientTransform",
        "gradientunits" => "gradientUnits",
        "kernelmatrix" => "kernelMatrix",
        "kernelunitlength" => "kernelUnitLength",
        "keypoints" => "keyPoints",
        "keysplines" => "keySplines",
        "keytimes" => "keyTimes",
        "lengthadjust" => "lengthAdjust",
        "limitingconeangle" => "limitingConeAngle",
        "markerheight" => "markerHeight",
        "markerunits" => "markerUnits",
        "markerwidth" => "markerWidth",
        "maskcontentunits" => "maskContentUnits",
        "maskunits" => "maskUnits",
        "numoctaves" => "numOctaves",
        "pathlength" => "pathLength",
        "patterncontentunits" => "patternContentUnits",
        "patterntransform" => "patternTransform",
        "patternunits" => "patternUnits",
        "pointsatx" => "pointsAtX",
        "pointsaty" => "pointsAtY",
        "pointsatz" => "pointsAtZ",
        "preservealpha" => "preserveAlpha",
        "preserveaspectratio" => "preserveAspectRatio",
        "primitiveunits" => "primitiveUnits",
        "refx" => "refX",
        "refy" => "refY",
        "repeatcount" => "repeatCount",
        "repeatdur" => "repeatDur",
        "requiredextensions" => "requiredExtensions",
        "requiredfeatures" => "requiredFeatures",
        "specularconstant" => "specularConstant",
        "specularexponent" => "specularExponent",
        "spreadmethod" => "spreadMethod",
        "startoffset" => "startOffset",
        "stddeviation" => "stdDeviation",
        "stitchtiles" => "stitchTiles",
        "surfacescale" => "surfaceScale",
        "systemlanguage" => "systemLanguage",
        "tablevalues" => "tableValues",
        "targetx" => "targetX",
        "targety" => "targetY",
        "textlength" => "textLength",
        "viewbox" => "viewBox",
        "viewtarget" => "viewTarget",
        "xchannelselector" => "xChannelSelector",
        "ychannelselector" => "yChannelSelector",
        "zoomandpan" => "zoomAndPan",
        _ => return None,
    })
}

fn foreign_attr_namespace(name: &str) -> AttrNamespace {
    match name {
        "xlink:actuate" | "xlink:arcrole" | "xlink:href" | "xlink:role" | "xlink:show" | "xlink:title"
        | "xlink:type" => AttrNamespace::XLink,
        "xml:lang" | "xml:space" => AttrNamespace::Xml,
        "xmlns" | "xmlns:xlink" => AttrNamespace::Xmlns,
        _ => AttrNamespace::None,
    }
}

/// Public identifier prefixes that select quirks mode.
const QUIRKS_PUBLIC_PREFIXES: [&str; 55] = [
    "+//silmaril//dtd html pro v0r11 19970101//",
    "-//as//dtd html 3.0 aswedit + extensions//",
    "-//advasoft ltd//dtd html 3.0 aswedit + extensions//",
    "-//ietf//dtd html 2.0 level 1//",
    "-//ietf//dtd html 2.0 level 2//",
    "-//ietf//dtd html 2.0 strict level 1//",
    "-//ietf//dtd html 2.0 strict level 2//",
    "-//ietf//dtd html 2.0 strict//",
    "-//ietf//dtd html 2.0//",
    "-//ietf//dtd html 2.1e//",
    "-//ietf//dtd html 3.0//",
    "-//ietf//dtd html 3.2 final//",
    "-//ietf//dtd html 3.2//",
    "-//ietf//dtd html 3//",
    "-//ietf//dtd html level 0//",
    "-//ietf//dtd html level 1//",
    "-//ietf//dtd html level 2//",
    "-//ietf//dtd html level 3//",
    "-//ietf//dtd html strict level 0//",
    "-//ietf//dtd html strict level 1//",
    "-//ietf//dtd html strict level 2//",
    "-//ietf//dtd html strict level 3//",
    "-//ietf//dtd html strict//",
    "-//ietf//dtd html//",
    "-//metrius//dtd metrius presentational//",
    "-//microsoft//dtd internet explorer 2.0 html strict//",
    "-//microsoft//dtd internet explorer 2.0 html//",
    "-//microsoft//dtd internet explorer 2.0 tables//",
    "-//microsoft//dtd internet explorer 3.0 html strict//",
    "-//microsoft//dtd internet explorer 3.0 html//",
    "-//microsoft//dtd internet explorer 3.0 tables//",
    "-//netscape comm. corp.//dtd html//",
    "-//netscape comm. corp.//dtd strict html//",
    "-//o'reilly and associates//dtd html 2.0//",
    "-//o'reilly and associates//dtd html extended 1.0//",
    "-//o'reilly and associates//dtd html extended relaxed 1.0//",
    "-//sq//dtd html 2.0 hotmetal + extensions//",
    "-//softquad software//dtd hotmetal pro 6.0::19990601::extensions to html 4.0//",
    "-//softquad//dtd hotmetal pro 4.0::19971010::extensions to html 4.0//",
    "-//spyglass//dtd html 2.0 extended//",
    "-//sun microsystems corp.//dtd hotjava html//",
    "-//sun microsystems corp.//dtd hotjava strict html//",
    "-//w3c//dtd html 3 1995-03-24//",
    "-//w3c//dtd html 3.2 draft//",
    "-//w3c//dtd html 3.2 final//",
    "-//w3c//dtd html 3.2//",
    "-//w3c//dtd html 3.2s draft//",
    "-//w3c//dtd html 4.0 frameset//",
    "-//w3c//dtd html 4.0 transitional//",
    "-//w3c//dtd html experimental 19960712//",
    "-//w3c//dtd html experimental 970421//",
    "-//w3c//dtd w3 html//",
    "-//w3o//dtd w3 html 3.0//",
    "-//webtechs//dtd mozilla html 2.0//",
    "-//webtechs//dtd mozilla html//",
];

/// The document mode a DOCTYPE token selects.
fn quirks_from_doctype(doctype: &Doctype) -> QuirksMode {
    let public = doctype.public_id.as_deref().map(str::to_ascii_lowercase);
    let system = doctype.system_id.as_deref().map(str::to_ascii_lowercase);
    let html4 = |p: &str| {
        p.starts_with("-//w3c//dtd html 4.01 frameset//") || p.starts_with("-//w3c//dtd html 4.01 transitional//")
    };
    if doctype.force_quirks || doctype.name.as_deref() != Some("html") {
        return QuirksMode::Quirks;
    }
    if system.as_deref() == Some("http://www.ibm.com/data/dtd/v11/ibmxhtml1-transitional.dtd") {
        return QuirksMode::Quirks;
    }
    if let Some(p) = public.as_deref() {
        if matches!(p, "-//w3o//dtd w3 html strict 3.0//en//" | "-/w3c/dtd html 4.0 transitional/en" | "html")
            || QUIRKS_PUBLIC_PREFIXES.iter().any(|prefix| p.starts_with(prefix))
            || (system.is_none() && html4(p))
        {
            return QuirksMode::Quirks;
        }
        if p.starts_with("-//w3c//dtd xhtml 1.0 frameset//")
            || p.starts_with("-//w3c//dtd xhtml 1.0 transitional//")
            || (system.is_some() && html4(p))
        {
            return QuirksMode::LimitedQuirks;
        }
    }
    QuirksMode::NoQuirks
}

fn same_attrs(a: &Tag, b: &Tag) -> bool {
    a.attrs.len() == b.attrs.len() && a.attrs.iter().all(|attr| b.attrs.contains(attr))
}

/// An incremental HTML parser: the tokenizer and the tree construction state.
#[derive(Debug)]
pub struct HtmlParser {
    tkz: Tokenizer,
    doc: NodeId,
    mode: Mode,
    orig_mode: Mode,
    template_modes: Vec<Mode>,
    /// The stack of open elements, the root first.
    open: Vec<NodeId>,
    /// How many HTML `p` elements `open` holds: with none, the "p in button
    /// scope" test every block start tag makes is answered without a walk.
    open_p: usize,
    /// The list of active formatting elements.
    afe: Vec<FormatEntry>,
    head: Option<NodeId>,
    form: Option<NodeId>,
    scripting: bool,
    frameset_ok: bool,
    foster_parenting: bool,
    /// The context element when parsing a fragment.
    context: Option<NodeId>,
    /// Drop a line feed that directly follows `<pre>`, `<listing>`, `<textarea>`.
    ignore_lf: bool,
    /// Character tokens held back in the "in table text" mode, with whether
    /// each holds non-whitespace.
    pending_table_text: Vec<(String, bool)>,
    stopped: bool,
    max_nodes: Option<usize>,
    node_limit_exceeded: bool,
    detached_body: Option<NodeId>,
}

impl HtmlParser {
    /// A parser that builds into the (empty) document `doc`.
    pub fn new(doc: NodeId) -> Self {
        HtmlParser {
            tkz: Tokenizer::new(),
            doc,
            mode: Mode::Initial,
            orig_mode: Mode::Initial,
            template_modes: Vec::new(),
            open: Vec::new(),
            open_p: 0,
            afe: Vec::new(),
            head: None,
            form: None,
            scripting: true,
            frameset_ok: true,
            foster_parenting: false,
            context: None,
            ignore_lf: false,
            pending_table_text: Vec::new(),
            stopped: false,
            max_nodes: None,
            node_limit_exceeded: false,
            detached_body: None,
        }
    }

    /// Visits every DOM node retained by the parser between steps.
    pub fn visit_retained_nodes(&self, mut f: impl FnMut(NodeId)) {
        f(self.doc);
        for &id in &self.open { f(id); }
        for entry in &self.afe {
            if let FormatEntry::Element(id, _) = entry { f(*id); }
        }
        if let Some(id) = self.head { f(id); }
        if let Some(id) = self.form { f(id); }
        if let Some(id) = self.context { f(id); }
    }

    /// Stops parsing when the number of live arena nodes exceeds the limit.
    pub fn set_max_nodes(&mut self, max_nodes: Option<usize>) {
        self.max_nodes = max_nodes;
    }

    pub fn node_limit_exceeded(&self) -> bool { self.node_limit_exceeded }

    fn over_node_limit(&self, d: &Dom) -> bool {
        self.max_nodes.is_some_and(|limit| d.node_count() > limit)
    }

    /// Sets the scripting flag, which decides whether `noscript` holds raw
    /// text (on, the default) or markup (off). Call before the first `step`.
    pub fn set_scripting(&mut self, enabled: bool) {
        self.scripting = enabled;
    }

    /// Appends a chunk of input.
    pub fn feed(&mut self, input: &str) {
        self.tkz.feed(input);
    }

    /// Inserts input at the cursor of the script that is running, as
    /// `document.write` does: the text is parsed right after the script's
    /// end tag, before the rest of the fed input.
    pub fn insert_at_cursor(&mut self, input: &str) {
        self.tkz.insert_at_cursor(input);
    }

    /// Declares the end of the input.
    pub fn set_eof(&mut self) {
        self.tkz.set_eof();
    }

    /// Parses as far as the input reaches. Calling it again after
    /// [`ParseStep::ExecuteScript`] means that script has finished.
    pub fn step(&mut self, dom: &mut Dom) -> ParseStep {
        self.tkz.clear_insertion_points();
        self.run(dom)
    }

    /// Parses only the text inserted at the cursor so far, for a
    /// `document.write` call made while a script runs. A nested
    /// [`ParseStep::ExecuteScript`] is answered with [`Self::script_done`]
    /// once that script has run.
    pub fn step_inserted(&mut self, dom: &mut Dom) -> ParseStep {
        self.tkz.set_limited(true);
        let step = self.run(dom);
        self.tkz.set_limited(false);
        step
    }

    /// Tells the parser that the script of the last
    /// [`ParseStep::ExecuteScript`] has finished, which restores the cursor
    /// of the script around it. [`Self::step`] implies it.
    pub fn script_done(&mut self) {
        self.tkz.pop_insertion_point();
    }

    /// Parses a whole document. No script runs.
    pub fn parse_document(html: &str) -> (Dom, NodeId) {
        let (mut dom, doc) = Dom::new_document();
        let mut parser = HtmlParser::new(doc);
        parser.feed(html);
        parser.set_eof();
        while parser.step(&mut dom) != ParseStep::Done {}
        (dom, doc)
    }

    /// Parses `html` as the content of an element with the given name and
    /// namespace (the fragment parsing algorithm behind `innerHTML`) and
    /// returns a new document fragment holding the nodes.
    pub fn parse_fragment(dom: &mut Dom, context_tag: &str, context_ns: Namespace, html: &str) -> NodeId {
        Self::parse_fragment_inner(dom, context_tag, context_ns, html, None).expect("unbounded fragment")
    }

    /// Parses a fragment within the arena budget, excluding temporary parser scaffolding.
    /// On exhaustion, discards the partial fragment and preserves the caller's tree.
    pub fn parse_fragment_bounded(
        dom: &mut Dom, context_tag: &str, context_ns: Namespace, html: &str, max_nodes: usize,
    ) -> Option<NodeId> {
        Self::parse_fragment_inner(dom, context_tag, context_ns, html, Some(max_nodes))
    }

    fn parse_fragment_inner(
        dom: &mut Dom, context_tag: &str, context_ns: Namespace, html: &str, max_nodes: Option<usize>,
    ) -> Option<NodeId> {
        if html.is_empty() { return Some(dom.create_fragment()); }
        let start = dom.node_count();
        let holder = dom.create_document();
        let context = dom.create_element(context_ns, context_tag);
        let root = dom.create_element(Html, "html");
        let _ = dom.append_child(holder, root);
        let mut parser = HtmlParser::new(holder);
        let scaffold = dom.node_count() - start;
        parser.set_max_nodes(max_nodes.map(|max| max.saturating_add(scaffold)));
        parser.context = Some(context);
        if context_ns == Html {
            let state = match context_tag {
                "title" | "textarea" => State::Rcdata,
                "style" | "xmp" | "iframe" | "noembed" | "noframes" => State::Rawtext,
                "script" => State::ScriptData,
                "noscript" if parser.scripting => State::Rawtext,
                "plaintext" => State::Plaintext,
                _ => State::Data,
            };
            parser.tkz.set_state(state);
            if context_tag == "template" {
                parser.template_modes.push(Mode::InTemplate);
            }
        }
        parser.open.push(root);
        parser.reset_insertion_mode(dom);
        let mut rest = html;
        while !rest.is_empty() {
            let mut end = rest.len().min(16 * 1024);
            while !rest.is_char_boundary(end) { end -= 1; }
            parser.feed(&rest[..end]);
            rest = &rest[end..];
            let mut step = parser.step(dom);
            while matches!(step, ParseStep::ExecuteScript(_)) { step = parser.step(dom); }
            if parser.node_limit_exceeded() || step == ParseStep::Done { break; }
        }
        if !parser.node_limit_exceeded() {
            parser.set_eof();
            while parser.step(dom) != ParseStep::Done {}
        }
        let fragment = if parser.node_limit_exceeded() {
            None
        } else {
            let fragment = dom.create_fragment();
            let children: Vec<NodeId> = dom.children(root).collect();
            for child in children {
                let _ = dom.append_child(fragment, child);
            }
            Some(fragment)
        };
        dom.free_subtree(holder);
        dom.free_subtree(context);
        if let Some(body) = parser.detached_body { dom.free_subtree(body); }
        fragment
    }

    fn run(&mut self, d: &mut Dom) -> ParseStep {
        loop {
            if self.stopped {
                return ParseStep::Done;
            }
            if self.node_limit_exceeded || self.over_node_limit(d) {
                self.node_limit_exceeded = true;
                self.stop();
                return ParseStep::Done;
            }
            let foreign = self
                .adjusted_current()
                .and_then(|n| d.element_data(n))
                .is_some_and(|e| e.ns != Html);
            self.tkz.set_cdata_allowed(foreign);
            let Some(token) = self.tkz.next_token() else {
                return ParseStep::NeedInput;
            };
            let script = self.process(d, token);
            if self.node_limit_exceeded || self.over_node_limit(d) {
                self.node_limit_exceeded = true;
                self.stop();
                return ParseStep::Done;
            }
            if let Some(script) = script {
                self.tkz.push_insertion_point();
                return ParseStep::ExecuteScript(script);
            }
        }
    }

    // ----- the dispatcher -----

    fn process(&mut self, d: &mut Dom, mut token: Token) -> Option<NodeId> {
        if self.ignore_lf {
            self.ignore_lf = false;
            if let Token::Whitespace(s) = &mut token {
                if s.starts_with('\n') {
                    s.remove(0);
                    if s.is_empty() {
                        return None;
                    }
                }
            }
        }
        loop {
            let step = if self.html_rules_apply(d, &token) {
                self.html_step(d, self.mode, token)
            } else {
                self.foreign_content(d, token)
            };
            match step {
                Step::Done => return None,
                Step::Script(node) => return Some(node),
                Step::Reprocess(t) => {
                    if self.node_limit_exceeded || self.over_node_limit(d) {
                        self.node_limit_exceeded = true;
                        return None;
                    }
                    token = t;
                }
            }
        }
    }

    fn html_rules_apply(&self, d: &Dom, token: &Token) -> bool {
        let Some(e) = self.adjusted_current().and_then(|n| d.element_data(n)) else {
            return true;
        };
        if e.ns == Html || matches!(token, Token::Eof) {
            return true;
        }
        let is_char = matches!(token, Token::Whitespace(_) | Token::Text(_) | Token::Null);
        if is_mathml_text_integration_point(e) {
            match token {
                Token::StartTag(t) if t.name != "mglyph" && t.name != "malignmark" => return true,
                _ if is_char => return true,
                _ => {}
            }
        }
        if e.ns == MathMl && e.tag == "annotation-xml" {
            if let Token::StartTag(t) = token {
                if t.name == "svg" {
                    return true;
                }
            }
        }
        is_html_integration_point(e) && (is_char || matches!(token, Token::StartTag(_)))
    }

    fn html_step(&mut self, d: &mut Dom, mode: Mode, token: Token) -> Step {
        match mode {
            Mode::Initial => self.initial(d, token),
            Mode::BeforeHtml => self.before_html(d, token),
            Mode::BeforeHead => self.before_head(d, token),
            Mode::InHead => self.in_head(d, token),
            Mode::InHeadNoscript => self.in_head_noscript(d, token),
            Mode::AfterHead => self.after_head(d, token),
            Mode::InBody => self.in_body(d, token),
            Mode::Text => self.text(d, token),
            Mode::InTable => self.in_table(d, token),
            Mode::InTableText => self.in_table_text(d, token),
            Mode::InCaption => self.in_caption(d, token),
            Mode::InColumnGroup => self.in_column_group(d, token),
            Mode::InTableBody => self.in_table_body(d, token),
            Mode::InRow => self.in_row(d, token),
            Mode::InCell => self.in_cell(d, token),
            Mode::InSelect => self.in_select(d, token),
            Mode::InSelectInTable => self.in_select_in_table(d, token),
            Mode::InTemplate => self.in_template(d, token),
            Mode::AfterBody => self.after_body(d, token),
            Mode::InFrameset => self.in_frameset(d, token),
            Mode::AfterFrameset => self.after_frameset(d, token),
            Mode::AfterAfterBody => self.after_after_body(d, token),
            Mode::AfterAfterFrameset => self.after_after_frameset(d, token),
        }
    }

    // ----- the stack of open elements -----

    fn current(&self) -> Option<NodeId> {
        self.open.last().copied()
    }

    fn adjusted_current(&self) -> Option<NodeId> {
        match self.context {
            Some(context) if self.open.len() == 1 => Some(context),
            _ => self.current(),
        }
    }

    fn current_is(&self, d: &Dom, tag: &str) -> bool {
        self.current().is_some_and(|n| is_html(d, n, tag))
    }

    fn current_is_any(&self, d: &Dom, tags: &[&str]) -> bool {
        self.current().is_some_and(|n| is_html_any(d, n, tags))
    }

    fn push(&mut self, d: &Dom, node: NodeId) {
        if is_html(d, node, "p") {
            self.open_p += 1;
        }
        self.open.push(node);
    }

    fn pop(&mut self, d: &Dom) -> Option<NodeId> {
        let node = self.open.pop()?;
        if is_html(d, node, "p") {
            self.open_p -= 1;
        }
        Some(node)
    }

    fn remove_open_at(&mut self, d: &Dom, index: usize) {
        let node = self.open.remove(index);
        if is_html(d, node, "p") {
            self.open_p -= 1;
        }
    }

    fn open_index(&self, node: NodeId) -> Option<usize> {
        self.open.iter().rposition(|&n| n == node)
    }

    /// Pops down to and including the first HTML element with one of `tags`.
    fn pop_until(&mut self, d: &Dom, tags: &[&str]) {
        while let Some(node) = self.pop(d) {
            if is_html_any(d, node, tags) {
                break;
            }
        }
    }

    /// Pops until the stack is `len` elements long.
    fn pop_to_len(&mut self, d: &Dom, len: usize) {
        while self.open.len() > len {
            self.pop(d);
        }
    }

    fn has_open(&self, d: &Dom, tag: &str) -> bool {
        self.open.iter().any(|&n| is_html(d, n, tag))
    }

    fn in_scope(&self, d: &Dom, tags: &[&str], scope: Scope) -> bool {
        for &node in self.open.iter().rev() {
            let Some(e) = d.element_data(node) else {
                continue;
            };
            if e.ns == Html && tags.contains(&e.tag.as_str()) {
                return true;
            }
            if is_scope_boundary(e, scope) {
                return false;
            }
        }
        false
    }

    fn node_in_scope(&self, d: &Dom, target: NodeId) -> bool {
        for &node in self.open.iter().rev() {
            if node == target {
                return true;
            }
            if d.element_data(node).is_some_and(|e| is_scope_boundary(e, Scope::Default)) {
                return false;
            }
        }
        false
    }

    fn p_in_button_scope(&self, d: &Dom) -> bool {
        self.open_p > 0 && self.in_scope(d, &["p"], Scope::Button)
    }

    fn generate_implied_end_tags(&mut self, d: &Dom, except: Option<&str>) {
        while let Some(e) = self.current().and_then(|n| d.element_data(n)) {
            let implied = e.ns == Html
                && matches!(
                    e.tag.as_str(),
                    "dd" | "dt" | "li" | "optgroup" | "option" | "p" | "rb" | "rp" | "rt" | "rtc"
                )
                && except != Some(e.tag.as_str());
            if !implied {
                break;
            }
            self.pop(d);
        }
    }

    fn generate_all_implied_end_tags_thoroughly(&mut self, d: &Dom) {
        while self.current_is_any(
            d,
            &[
                "caption", "colgroup", "dd", "dt", "li", "optgroup", "option", "p", "rb", "rp", "rt", "rtc",
                "tbody", "td", "tfoot", "th", "thead", "tr",
            ],
        ) {
            self.pop(d);
        }
    }

    fn close_p(&mut self, d: &Dom) {
        self.generate_implied_end_tags(d, Some("p"));
        self.pop_until(d, &["p"]);
    }

    fn close_p_if_in_button_scope(&mut self, d: &Dom) {
        if self.p_in_button_scope(d) {
            self.close_p(d);
        }
    }

    fn clear_stack_back_to(&mut self, d: &Dom, tags: &[&str]) {
        while self.current().is_some() && !self.current_is_any(d, tags) {
            self.pop(d);
        }
    }

    fn stop(&mut self) {
        self.open.clear();
        self.open_p = 0;
        self.stopped = true;
    }

    // ----- the list of active formatting elements -----

    fn afe_index(&self, node: NodeId) -> Option<usize> {
        self.afe.iter().rposition(|e| matches!(e, FormatEntry::Element(n, _) if *n == node))
    }

    /// The last formatting element named `name` after the last marker.
    fn afe_after_marker(&self, name: &str) -> Option<usize> {
        for (i, entry) in self.afe.iter().enumerate().rev() {
            match entry {
                FormatEntry::Marker => return None,
                FormatEntry::Element(_, tag) if tag.name == name => return Some(i),
                FormatEntry::Element(..) => {}
            }
        }
        None
    }

    /// Pushes a formatting element, keeping at most three equal ones after
    /// the last marker (the "Noah's Ark" clause).
    fn push_format(&mut self, node: NodeId, tag: Tag) {
        let mut equal = 0;
        let mut earliest = None;
        for (i, entry) in self.afe.iter().enumerate().rev() {
            match entry {
                FormatEntry::Marker => break,
                FormatEntry::Element(_, t) => {
                    if t.name == tag.name && same_attrs(t, &tag) {
                        equal += 1;
                        earliest = Some(i);
                    }
                }
            }
        }
        if equal >= 3 {
            if let Some(i) = earliest {
                self.afe.remove(i);
            }
        }
        self.afe.push(FormatEntry::Element(node, tag));
    }

    fn clear_afe_to_marker(&mut self) {
        while let Some(entry) = self.afe.pop() {
            if matches!(entry, FormatEntry::Marker) {
                break;
            }
        }
    }

    fn afe_entry_is_open(&self, index: usize) -> bool {
        match &self.afe[index] {
            FormatEntry::Marker => true,
            FormatEntry::Element(node, _) => self.open.iter().rev().any(|n| n == node),
        }
    }

    fn reconstruct_formatting(&mut self, d: &mut Dom) {
        if self.afe.is_empty() || self.afe_entry_is_open(self.afe.len() - 1) {
            return;
        }
        let mut first = self.afe.len() - 1;
        while first > 0 && !self.afe_entry_is_open(first - 1) {
            first -= 1;
        }
        for i in first..self.afe.len() {
            if self.over_node_limit(d) {
                self.node_limit_exceeded = true;
                return;
            }
            let FormatEntry::Element(_, tag) = &self.afe[i] else {
                continue;
            };
            let tag = tag.clone();
            let node = self.insert_html(d, &tag);
            self.afe[i] = FormatEntry::Element(node, tag);
        }
    }

    // ----- creating and inserting nodes -----

    /// The "appropriate place for inserting a node": a parent and the child
    /// to insert before (`None` appends).
    fn appropriate_place(&self, d: &Dom, override_target: Option<NodeId>) -> (NodeId, Option<NodeId>) {
        let target = override_target.or(self.current()).unwrap_or(self.doc);
        let mut parent = target;
        let mut before = None;
        if self.foster_parenting && is_html_any(d, target, &["table", "tbody", "tfoot", "thead", "tr"]) {
            let last_template = self.open.iter().rposition(|&n| is_html(d, n, "template"));
            let last_table = self.open.iter().rposition(|&n| is_html(d, n, "table"));
            match (last_template, last_table) {
                (Some(template), table) if table.is_none_or(|table| template > table) => {
                    parent = self.open[template];
                }
                (_, None) => parent = self.open.first().copied().unwrap_or(target),
                (_, Some(table)) => {
                    let node = self.open[table];
                    match d.parent(node) {
                        Some(p) => {
                            parent = p;
                            before = Some(node);
                        }
                        None => parent = self.open[table.saturating_sub(1)],
                    }
                }
            }
        } else if self.open.len() > MAX_TREE_DEPTH && override_target.is_none() {
            if let Some(above) = d.parent(target).filter(|&p| d.element_data(p).is_some()) {
                parent = above;
            }
        }
        if before.is_none() {
            if let Some(content) = d.template_content(parent) {
                parent = content;
            }
        }
        (parent, before)
    }

    fn insert_at(&mut self, d: &mut Dom, node: NodeId, place: (NodeId, Option<NodeId>)) {
        // The tree may have been changed by a script in ways the standard's
        // parser never produces; an insertion the DOM refuses is dropped.
        let _ = d.insert_before(place.0, node, place.1);
    }

    fn create_element_for(&mut self, d: &mut Dom, tag: &Tag, ns: Namespace, intended_parent: NodeId) -> NodeId {
        let name = match ns {
            Svg => svg_tag_name(&tag.name).unwrap_or(&tag.name),
            _ => &tag.name,
        };
        let el = d.create_element(ns, name);
        for (attr, value) in &tag.attrs {
            match ns {
                Html => d.set_attr(el, attr, value),
                Svg => d.set_attr_ns(el, foreign_attr_namespace(attr), svg_attr_name(attr).unwrap_or(attr), value),
                MathMl => {
                    let name = if attr == "definitionurl" { "definitionURL" } else { attr };
                    d.set_attr_ns(el, foreign_attr_namespace(attr), name, value);
                }
            }
        }
        if ns == Html && is_form_associated(&tag.name) {
            if let Some(form) = self.form {
                let listed = tag.name != "img";
                if !self.has_open(d, "template")
                    && !(listed && tag.attr("form").is_some())
                    && d.subtree_root(intended_parent) == d.subtree_root(form)
                {
                    if let Some(state) = d.form_state_mut(el) {
                        state.owner = Some(form);
                    }
                }
            }
        }
        el
    }

    fn insert_element(&mut self, d: &mut Dom, tag: &Tag, ns: Namespace) -> NodeId {
        let place = self.appropriate_place(d, None);
        let el = self.create_element_for(d, tag, ns, place.0);
        self.insert_at(d, el, place);
        self.push(d, el);
        el
    }

    fn insert_html(&mut self, d: &mut Dom, tag: &Tag) -> NodeId {
        self.insert_element(d, tag, Html)
    }

    fn insert_text(&mut self, d: &mut Dom, text: &str) {
        let (parent, before) = self.appropriate_place(d, None);
        if d.node(parent).is_some_and(|n| n.is_document()) {
            return;
        }
        let previous = match before {
            Some(b) => d.prev_sibling(b),
            None => d.last_child(parent),
        };
        match previous {
            Some(prev) if d.node(prev).is_some_and(|n| n.is_text()) => d.append_character_data(prev, text),
            _ => {
                let node = d.create_text(text);
                self.insert_at(d, node, (parent, before));
            }
        }
    }

    fn insert_comment(&mut self, d: &mut Dom, data: &str) {
        let place = self.appropriate_place(d, None);
        let node = d.create_comment(data);
        self.insert_at(d, node, place);
    }

    fn append_comment(&mut self, d: &mut Dom, parent: NodeId, data: &str) {
        let node = d.create_comment(data);
        self.insert_at(d, node, (parent, None));
    }

    /// The generic raw text and RCDATA element parsing algorithms.
    fn parse_text_element(&mut self, d: &mut Dom, tag: &Tag, state: State) {
        self.insert_html(d, tag);
        self.tkz.set_state(state);
        self.orig_mode = self.mode;
        self.mode = Mode::Text;
    }

    fn merge_attrs(d: &mut Dom, el: NodeId, tag: &Tag) {
        for (name, value) in &tag.attrs {
            if !d.has_attr(el, name) {
                d.set_attr(el, name, value);
            }
        }
    }

    fn reset_insertion_mode(&mut self, d: &Dom) {
        for i in (0..self.open.len()).rev() {
            let last = i == 0;
            let node = match self.context {
                Some(context) if last => context,
                _ => self.open[i],
            };
            let Some(e) = d.element_data(node).filter(|e| e.ns == Html) else {
                if last {
                    break;
                }
                continue;
            };
            let mode = match e.tag.as_str() {
                "select" => {
                    let mut mode = Mode::InSelect;
                    if !last {
                        for &ancestor in self.open[..i].iter().rev() {
                            if is_html(d, ancestor, "template") {
                                break;
                            }
                            if is_html(d, ancestor, "table") {
                                mode = Mode::InSelectInTable;
                                break;
                            }
                        }
                    }
                    mode
                }
                "td" | "th" if !last => Mode::InCell,
                "tr" => Mode::InRow,
                "tbody" | "thead" | "tfoot" => Mode::InTableBody,
                "caption" => Mode::InCaption,
                "colgroup" => Mode::InColumnGroup,
                "table" => Mode::InTable,
                "template" => self.template_modes.last().copied().unwrap_or(Mode::InBody),
                "head" if !last => Mode::InHead,
                "body" => Mode::InBody,
                "frameset" => Mode::InFrameset,
                "html" => {
                    if self.head.is_none() {
                        Mode::BeforeHead
                    } else {
                        Mode::AfterHead
                    }
                }
                _ if last => Mode::InBody,
                _ => continue,
            };
            self.mode = mode;
            return;
        }
        self.mode = Mode::InBody;
    }

    // ----- the insertion modes -----

    fn initial(&mut self, d: &mut Dom, token: Token) -> Step {
        match token {
            Token::Whitespace(_) => Step::Done,
            Token::Comment(c) => {
                self.append_comment(d, self.doc, &c);
                Step::Done
            }
            Token::Doctype(doctype) => {
                let node = d.create_doctype(
                    doctype.name.as_deref().unwrap_or(""),
                    doctype.public_id.as_deref().unwrap_or(""),
                    doctype.system_id.as_deref().unwrap_or(""),
                );
                self.insert_at(d, node, (self.doc, None));
                d.set_quirks_mode(self.doc, quirks_from_doctype(&doctype));
                self.mode = Mode::BeforeHtml;
                Step::Done
            }
            token => {
                d.set_quirks_mode(self.doc, QuirksMode::Quirks);
                self.mode = Mode::BeforeHtml;
                Step::Reprocess(token)
            }
        }
    }

    fn before_html(&mut self, d: &mut Dom, token: Token) -> Step {
        match &token {
            Token::Doctype(_) | Token::Whitespace(_) => return Step::Done,
            Token::Comment(c) => {
                self.append_comment(d, self.doc, c);
                return Step::Done;
            }
            Token::StartTag(t) if t.name == "html" => {
                let el = self.create_element_for(d, t, Html, self.doc);
                self.insert_at(d, el, (self.doc, None));
                self.push(d, el);
                self.mode = Mode::BeforeHead;
                return Step::Done;
            }
            Token::EndTag(t) if !matches!(t.name.as_str(), "head" | "body" | "html" | "br") => return Step::Done,
            _ => {}
        }
        let el = d.create_element(Html, "html");
        self.insert_at(d, el, (self.doc, None));
        self.push(d, el);
        self.mode = Mode::BeforeHead;
        Step::Reprocess(token)
    }

    fn before_head(&mut self, d: &mut Dom, token: Token) -> Step {
        match &token {
            Token::Whitespace(_) | Token::Doctype(_) => return Step::Done,
            Token::Comment(c) => {
                self.insert_comment(d, c);
                return Step::Done;
            }
            Token::StartTag(t) if t.name == "html" => return self.in_body(d, token),
            Token::StartTag(t) if t.name == "head" => {
                self.head = Some(self.insert_html(d, t));
                self.mode = Mode::InHead;
                return Step::Done;
            }
            Token::EndTag(t) if !matches!(t.name.as_str(), "head" | "body" | "html" | "br") => return Step::Done,
            _ => {}
        }
        self.head = Some(self.insert_html(d, &Tag::named("head")));
        self.mode = Mode::InHead;
        Step::Reprocess(token)
    }

    fn in_head(&mut self, d: &mut Dom, token: Token) -> Step {
        match &token {
            Token::Whitespace(s) => {
                self.insert_text(d, s);
                return Step::Done;
            }
            Token::Comment(c) => {
                self.insert_comment(d, c);
                return Step::Done;
            }
            Token::Doctype(_) => return Step::Done,
            Token::StartTag(t) => match t.name.as_str() {
                "html" => return self.in_body(d, token),
                "base" | "basefont" | "bgsound" | "link" | "meta" => {
                    self.insert_html(d, t);
                    self.pop(d);
                    return Step::Done;
                }
                "title" => {
                    self.parse_text_element(d, t, State::Rcdata);
                    return Step::Done;
                }
                "noscript" if !self.scripting => {
                    self.insert_html(d, t);
                    self.mode = Mode::InHeadNoscript;
                    return Step::Done;
                }
                "noscript" | "noframes" | "style" => {
                    self.parse_text_element(d, t, State::Rawtext);
                    return Step::Done;
                }
                "script" => {
                    let el = self.insert_html(d, t);
                    d.set_script_flags(el, true, self.context.is_some());
                    self.tkz.set_state(State::ScriptData);
                    self.orig_mode = self.mode;
                    self.mode = Mode::Text;
                    return Step::Done;
                }
                "template" => {
                    self.insert_html(d, t);
                    self.afe.push(FormatEntry::Marker);
                    self.frameset_ok = false;
                    self.mode = Mode::InTemplate;
                    self.template_modes.push(Mode::InTemplate);
                    return Step::Done;
                }
                "head" => return Step::Done,
                _ => {}
            },
            Token::EndTag(t) => match t.name.as_str() {
                "head" => {
                    self.pop(d);
                    self.mode = Mode::AfterHead;
                    return Step::Done;
                }
                "template" => {
                    if self.has_open(d, "template") {
                        self.generate_all_implied_end_tags_thoroughly(d);
                        let template = self.open.iter().rev().copied().find(|&n| is_html(d, n, "template"));
                        self.pop_until(d, &["template"]);
                        self.clear_afe_to_marker();
                        self.template_modes.pop();
                        self.reset_insertion_mode(d);
                        if let Some(template) = template {
                            self.declarative_shadow_root(d, template);
                        }
                    }
                    return Step::Done;
                }
                "body" | "html" | "br" => {}
                _ => return Step::Done,
            },
            _ => {}
        }
        self.pop(d);
        self.mode = Mode::AfterHead;
        Step::Reprocess(token)
    }

    /// Declarative shadow DOM: a closed `<template shadowrootmode>` becomes
    /// its parent's shadow root, its content moved in. When the parent
    /// cannot take one, it stays an ordinary template. Not in fragments.
    fn declarative_shadow_root(&mut self, d: &mut Dom, template: NodeId) {
        let mode = match d.get_attr(template, "shadowrootmode") {
            _ if self.context.is_some() => return,
            Some(m) if m.eq_ignore_ascii_case("open") => ShadowMode::Open,
            Some(m) if m.eq_ignore_ascii_case("closed") => ShadowMode::Closed,
            _ => return,
        };
        let (Some(host), Some(content)) = (d.parent(template), d.template_content(template)) else {
            return;
        };
        let delegates_focus = d.has_attr(template, "shadowrootdelegatesfocus");
        if let Ok(shadow) = d.attach_shadow(host, mode, delegates_focus) {
            let _ = d.append_child(shadow, content);
            d.free_subtree(template);
        }
    }

    fn in_head_noscript(&mut self, d: &mut Dom, token: Token) -> Step {
        match &token {
            Token::Doctype(_) => return Step::Done,
            Token::Whitespace(_) | Token::Comment(_) => return self.in_head(d, token),
            Token::StartTag(t) => match t.name.as_str() {
                "html" => return self.in_body(d, token),
                "basefont" | "bgsound" | "link" | "meta" | "noframes" | "style" => return self.in_head(d, token),
                "head" | "noscript" => return Step::Done,
                _ => {}
            },
            Token::EndTag(t) => match t.name.as_str() {
                "noscript" => {
                    self.pop(d);
                    self.mode = Mode::InHead;
                    return Step::Done;
                }
                "br" => {}
                _ => return Step::Done,
            },
            _ => {}
        }
        self.pop(d);
        self.mode = Mode::InHead;
        Step::Reprocess(token)
    }

    fn after_head(&mut self, d: &mut Dom, token: Token) -> Step {
        match &token {
            Token::Whitespace(s) => {
                self.insert_text(d, s);
                return Step::Done;
            }
            Token::Comment(c) => {
                self.insert_comment(d, c);
                return Step::Done;
            }
            Token::Doctype(_) => return Step::Done,
            Token::StartTag(t) => match t.name.as_str() {
                "html" => return self.in_body(d, token),
                "body" => {
                    self.insert_html(d, t);
                    self.frameset_ok = false;
                    self.mode = Mode::InBody;
                    return Step::Done;
                }
                "frameset" => {
                    self.insert_html(d, t);
                    self.mode = Mode::InFrameset;
                    return Step::Done;
                }
                "base" | "basefont" | "bgsound" | "link" | "meta" | "noframes" | "script" | "style" | "template"
                | "title" => {
                    let Some(head) = self.head else {
                        return Step::Done;
                    };
                    self.push(d, head);
                    let step = self.in_head(d, token);
                    if let Some(index) = self.open_index(head) {
                        self.remove_open_at(d, index);
                    }
                    return step;
                }
                "head" => return Step::Done,
                _ => {}
            },
            Token::EndTag(t) => match t.name.as_str() {
                "template" => return self.in_head(d, token),
                "body" | "html" | "br" => {}
                _ => return Step::Done,
            },
            _ => {}
        }
        self.insert_html(d, &Tag::named("body"));
        self.mode = Mode::InBody;
        Step::Reprocess(token)
    }

    fn in_body(&mut self, d: &mut Dom, token: Token) -> Step {
        match token {
            Token::Null | Token::Doctype(_) => Step::Done,
            Token::Whitespace(s) => {
                self.reconstruct_formatting(d);
                self.insert_text(d, &s);
                Step::Done
            }
            Token::Text(s) => {
                self.reconstruct_formatting(d);
                self.insert_text(d, &s);
                self.frameset_ok = false;
                Step::Done
            }
            Token::Comment(c) => {
                self.insert_comment(d, &c);
                Step::Done
            }
            Token::StartTag(tag) => self.in_body_start(d, tag),
            Token::EndTag(tag) => self.in_body_end(d, tag),
            Token::Eof => {
                if !self.template_modes.is_empty() {
                    return self.in_template(d, Token::Eof);
                }
                self.stop();
                Step::Done
            }
        }
    }

    fn in_body_start(&mut self, d: &mut Dom, mut tag: Tag) -> Step {
        match tag.name.as_str() {
            "html" => {
                if !self.has_open(d, "template") {
                    if let Some(&root) = self.open.first() {
                        Self::merge_attrs(d, root, &tag);
                    }
                }
            }
            "base" | "basefont" | "bgsound" | "link" | "meta" | "noframes" | "script" | "style" | "template"
            | "title" => return self.in_head(d, Token::StartTag(tag)),
            "body" => {
                let body = self.open.get(1).copied().filter(|&n| is_html(d, n, "body"));
                if let Some(body) = body {
                    if !self.has_open(d, "template") {
                        self.frameset_ok = false;
                        Self::merge_attrs(d, body, &tag);
                    }
                }
            }
            "frameset" => {
                let body = self.open.get(1).copied().filter(|&n| is_html(d, n, "body"));
                if let Some(body) = body {
                    if self.frameset_ok {
                        d.detach(body);
                        if self.context.is_some() { self.detached_body = Some(body); }
                        self.pop_to_len(d, 1);
                        self.insert_html(d, &tag);
                        self.mode = Mode::InFrameset;
                    }
                }
            }
            "address" | "article" | "aside" | "blockquote" | "center" | "details" | "dialog" | "dir" | "div"
            | "dl" | "fieldset" | "figcaption" | "figure" | "footer" | "header" | "hgroup" | "main" | "menu"
            | "nav" | "ol" | "p" | "search" | "section" | "summary" | "ul" => {
                self.close_p_if_in_button_scope(d);
                self.insert_html(d, &tag);
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                self.close_p_if_in_button_scope(d);
                if self.current_is_any(d, &HEADINGS) {
                    self.pop(d);
                }
                self.insert_html(d, &tag);
            }
            "pre" | "listing" => {
                self.close_p_if_in_button_scope(d);
                self.insert_html(d, &tag);
                self.ignore_lf = true;
                self.frameset_ok = false;
            }
            "form" => {
                let in_template = self.has_open(d, "template");
                if self.form.is_none() || in_template {
                    self.close_p_if_in_button_scope(d);
                    let el = self.insert_html(d, &tag);
                    if !in_template {
                        self.form = Some(el);
                    }
                }
            }
            "li" | "dd" | "dt" => {
                self.frameset_ok = false;
                let closes: &[&str] = if tag.name == "li" { &["li"] } else { &["dd", "dt"] };
                for i in (0..self.open.len()).rev() {
                    let node = self.open[i];
                    let Some(e) = d.element_data(node) else {
                        continue;
                    };
                    if e.ns == Html && closes.contains(&e.tag.as_str()) {
                        let name = e.tag.clone();
                        self.generate_implied_end_tags(d, Some(&name));
                        self.pop_until(d, &[name.as_str()]);
                        break;
                    }
                    if is_special(e) && !is_html_any(d, node, &["address", "div", "p"]) {
                        break;
                    }
                }
                self.close_p_if_in_button_scope(d);
                self.insert_html(d, &tag);
            }
            "plaintext" => {
                self.close_p_if_in_button_scope(d);
                self.insert_html(d, &tag);
                self.tkz.set_state(State::Plaintext);
            }
            "button" => {
                if self.in_scope(d, &["button"], Scope::Default) {
                    self.generate_implied_end_tags(d, None);
                    self.pop_until(d, &["button"]);
                }
                self.reconstruct_formatting(d);
                self.insert_html(d, &tag);
                self.frameset_ok = false;
            }
            "a" => {
                if let Some(index) = self.afe_after_marker("a") {
                    let FormatEntry::Element(old, _) = self.afe[index] else {
                        return Step::Done;
                    };
                    self.adoption_agency(d, "a");
                    if let Some(i) = self.afe_index(old) {
                        self.afe.remove(i);
                    }
                    if let Some(i) = self.open_index(old) {
                        self.remove_open_at(d, i);
                    }
                }
                self.reconstruct_formatting(d);
                let el = self.insert_html(d, &tag);
                self.push_format(el, tag);
            }
            "b" | "big" | "code" | "em" | "font" | "i" | "s" | "small" | "strike" | "strong" | "tt" | "u" => {
                self.reconstruct_formatting(d);
                let el = self.insert_html(d, &tag);
                self.push_format(el, tag);
            }
            "nobr" => {
                self.reconstruct_formatting(d);
                if self.in_scope(d, &["nobr"], Scope::Default) {
                    self.adoption_agency(d, "nobr");
                    self.reconstruct_formatting(d);
                }
                let el = self.insert_html(d, &tag);
                self.push_format(el, tag);
            }
            "applet" | "marquee" | "object" => {
                self.reconstruct_formatting(d);
                self.insert_html(d, &tag);
                self.afe.push(FormatEntry::Marker);
                self.frameset_ok = false;
            }
            "table" => {
                if d.quirks_mode(self.doc) != QuirksMode::Quirks {
                    self.close_p_if_in_button_scope(d);
                }
                self.insert_html(d, &tag);
                self.frameset_ok = false;
                self.mode = Mode::InTable;
            }
            "area" | "br" | "embed" | "img" | "keygen" | "wbr" => {
                self.reconstruct_formatting(d);
                self.insert_html(d, &tag);
                self.pop(d);
                self.frameset_ok = false;
            }
            "input" => {
                self.reconstruct_formatting(d);
                self.insert_html(d, &tag);
                self.pop(d);
                if !tag.attr("type").is_some_and(|t| t.eq_ignore_ascii_case("hidden")) {
                    self.frameset_ok = false;
                }
            }
            "param" | "source" | "track" => {
                self.insert_html(d, &tag);
                self.pop(d);
            }
            "hr" => {
                self.close_p_if_in_button_scope(d);
                self.insert_html(d, &tag);
                self.pop(d);
                self.frameset_ok = false;
            }
            "image" => {
                tag.name = "img".to_string();
                return Step::Reprocess(Token::StartTag(tag));
            }
            "textarea" => {
                self.insert_html(d, &tag);
                self.ignore_lf = true;
                self.tkz.set_state(State::Rcdata);
                self.orig_mode = self.mode;
                self.frameset_ok = false;
                self.mode = Mode::Text;
            }
            "xmp" => {
                self.close_p_if_in_button_scope(d);
                self.reconstruct_formatting(d);
                self.frameset_ok = false;
                self.parse_text_element(d, &tag, State::Rawtext);
            }
            "iframe" => {
                self.frameset_ok = false;
                self.parse_text_element(d, &tag, State::Rawtext);
            }
            "noembed" => self.parse_text_element(d, &tag, State::Rawtext),
            "noscript" if self.scripting => self.parse_text_element(d, &tag, State::Rawtext),
            "select" => {
                self.reconstruct_formatting(d);
                self.insert_html(d, &tag);
                self.frameset_ok = false;
                self.mode = match self.mode {
                    Mode::InTable | Mode::InCaption | Mode::InTableBody | Mode::InRow | Mode::InCell => {
                        Mode::InSelectInTable
                    }
                    _ => Mode::InSelect,
                };
            }
            "optgroup" | "option" => {
                if self.current_is(d, "option") {
                    self.pop(d);
                }
                self.reconstruct_formatting(d);
                self.insert_html(d, &tag);
            }
            "rb" | "rtc" => {
                if self.in_scope(d, &["ruby"], Scope::Default) {
                    self.generate_implied_end_tags(d, None);
                }
                self.insert_html(d, &tag);
            }
            "rp" | "rt" => {
                if self.in_scope(d, &["ruby"], Scope::Default) {
                    self.generate_implied_end_tags(d, Some("rtc"));
                }
                self.insert_html(d, &tag);
            }
            "math" | "svg" => {
                self.reconstruct_formatting(d);
                let ns = if tag.name == "math" { MathMl } else { Svg };
                self.insert_element(d, &tag, ns);
                if tag.self_closing {
                    self.pop(d);
                }
            }
            "caption" | "col" | "colgroup" | "frame" | "head" | "tbody" | "td" | "tfoot" | "th" | "thead" | "tr" => {}
            _ => {
                self.reconstruct_formatting(d);
                self.insert_html(d, &tag);
            }
        }
        Step::Done
    }

    fn in_body_end(&mut self, d: &mut Dom, tag: Tag) -> Step {
        let name = tag.name.as_str();
        match name {
            "template" => return self.in_head(d, Token::EndTag(tag)),
            "body" | "html" => {
                if self.in_scope(d, &["body"], Scope::Default) {
                    self.mode = Mode::AfterBody;
                    if name == "html" {
                        return Step::Reprocess(Token::EndTag(tag));
                    }
                }
            }
            "address" | "article" | "aside" | "blockquote" | "button" | "center" | "details" | "dialog" | "dir"
            | "div" | "dl" | "fieldset" | "figcaption" | "figure" | "footer" | "header" | "hgroup" | "listing"
            | "main" | "menu" | "nav" | "ol" | "pre" | "search" | "section" | "summary" | "ul" => {
                if self.in_scope(d, &[name], Scope::Default) {
                    self.generate_implied_end_tags(d, None);
                    self.pop_until(d, &[name]);
                }
            }
            "form" => {
                if !self.has_open(d, "template") {
                    let node = self.form.take();
                    if let Some(node) = node.filter(|&n| self.node_in_scope(d, n)) {
                        self.generate_implied_end_tags(d, None);
                        if let Some(index) = self.open_index(node) {
                            self.remove_open_at(d, index);
                        }
                    }
                } else if self.in_scope(d, &["form"], Scope::Default) {
                    self.generate_implied_end_tags(d, None);
                    self.pop_until(d, &["form"]);
                }
            }
            "p" => {
                if !self.p_in_button_scope(d) {
                    self.insert_html(d, &Tag::named("p"));
                }
                self.close_p(d);
            }
            "li" => {
                if self.in_scope(d, &["li"], Scope::ListItem) {
                    self.generate_implied_end_tags(d, Some("li"));
                    self.pop_until(d, &["li"]);
                }
            }
            "dd" | "dt" => {
                if self.in_scope(d, &[name], Scope::Default) {
                    self.generate_implied_end_tags(d, Some(name));
                    self.pop_until(d, &[name]);
                }
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                if self.in_scope(d, &HEADINGS, Scope::Default) {
                    self.generate_implied_end_tags(d, None);
                    self.pop_until(d, &HEADINGS);
                }
            }
            "a" | "b" | "big" | "code" | "em" | "font" | "i" | "nobr" | "s" | "small" | "strike" | "strong"
            | "tt" | "u" => {
                if !self.adoption_agency(d, name) {
                    self.any_other_end_tag(d, name);
                }
            }
            "applet" | "marquee" | "object" => {
                if self.in_scope(d, &[name], Scope::Default) {
                    self.generate_implied_end_tags(d, None);
                    self.pop_until(d, &[name]);
                    self.clear_afe_to_marker();
                }
            }
            "br" => return self.in_body_start(d, Tag::named("br")),
            _ => self.any_other_end_tag(d, name),
        }
        Step::Done
    }

    fn any_other_end_tag(&mut self, d: &mut Dom, name: &str) {
        for i in (0..self.open.len()).rev() {
            let Some(e) = d.element_data(self.open[i]) else {
                continue;
            };
            if e.ns == Html && e.tag == name {
                self.generate_implied_end_tags(d, Some(name));
                self.pop_to_len(d, i);
                return;
            }
            if is_special(e) {
                return;
            }
        }
    }

    /// The adoption agency algorithm. Returns `false` when the end tag is to
    /// be handled as "any other end tag" instead.
    fn adoption_agency(&mut self, d: &mut Dom, subject: &str) -> bool {
        if let Some(current) = self.current() {
            if is_html(d, current, subject) && self.afe_index(current).is_none() {
                self.pop(d);
                return true;
            }
        }
        for _ in 0..8 {
            if self.over_node_limit(d) {
                self.node_limit_exceeded = true;
                return true;
            }
            let Some(fe_afe) = self.afe_after_marker(subject) else {
                return false;
            };
            let FormatEntry::Element(fe, fe_tag) = &self.afe[fe_afe] else {
                return true;
            };
            let (fe, fe_tag) = (*fe, fe_tag.clone());
            let Some(fe_open) = self.open_index(fe) else {
                self.afe.remove(fe_afe);
                return true;
            };
            if !self.node_in_scope(d, fe) {
                return true;
            }
            let furthest_open = (fe_open + 1..self.open.len())
                .find(|&i| d.element_data(self.open[i]).is_some_and(is_special));
            let Some(furthest_open) = furthest_open else {
                self.pop_to_len(d, fe_open);
                self.afe.remove(fe_afe);
                return true;
            };
            if fe_open == 0 {
                return true;
            }
            let furthest = self.open[furthest_open];
            let common_ancestor = self.open[fe_open - 1];
            let mut bookmark = fe_afe;
            let mut node_index = furthest_open;
            let mut last = furthest;
            let mut inner = 0;
            loop {
                inner += 1;
                // The element above the last one visited; when that one was
                // removed, its slot now holds the element below it.
                node_index -= 1;
                let node = self.open[node_index];
                if node == fe {
                    break;
                }
                let mut node_afe = self.afe_index(node);
                if inner > 3 {
                    if let Some(i) = node_afe.take() {
                        self.afe.remove(i);
                        if i < bookmark {
                            bookmark -= 1;
                        }
                    }
                }
                let Some(node_afe) = node_afe else {
                    self.remove_open_at(d, node_index);
                    continue;
                };
                let FormatEntry::Element(_, tag) = &self.afe[node_afe] else {
                    continue;
                };
                let tag = tag.clone();
                let replacement = self.create_element_for(d, &tag, Html, common_ancestor);
                self.afe[node_afe] = FormatEntry::Element(replacement, tag);
                self.open[node_index] = replacement;
                if last == furthest {
                    bookmark = node_afe + 1;
                }
                self.insert_at(d, last, (replacement, None));
                last = replacement;
            }
            let place = self.appropriate_place(d, Some(common_ancestor));
            self.insert_at(d, last, place);
            let replacement = self.create_element_for(d, &fe_tag, Html, furthest);
            let children: Vec<NodeId> = d.children(furthest).collect();
            for child in children {
                self.insert_at(d, child, (replacement, None));
            }
            self.insert_at(d, replacement, (furthest, None));
            if let Some(i) = self.afe_index(fe) {
                self.afe.remove(i);
                if i < bookmark {
                    bookmark -= 1;
                }
            }
            let bookmark = bookmark.min(self.afe.len());
            self.afe.insert(bookmark, FormatEntry::Element(replacement, fe_tag));
            if let Some(i) = self.open_index(fe) {
                self.remove_open_at(d, i);
            }
            let below = self.open_index(furthest).map_or(self.open.len(), |i| i + 1);
            self.open.insert(below, replacement);
        }
        true
    }

    fn text(&mut self, d: &mut Dom, token: Token) -> Step {
        match token {
            Token::Whitespace(s) | Token::Text(s) => {
                self.insert_text(d, &s);
                Step::Done
            }
            Token::Eof => {
                if let Some(current) = self.current() {
                    if is_html(d, current, "script") {
                        d.set_script_flags(current, true, true);
                    }
                }
                self.pop(d);
                self.mode = self.orig_mode;
                Step::Reprocess(Token::Eof)
            }
            Token::EndTag(tag) => {
                let node = self.pop(d);
                self.mode = self.orig_mode;
                match node {
                    // A script inside a template is inert content: it never runs.
                    Some(script)
                        if tag.name == "script"
                            && self.context.is_none()
                            && !self.has_open(d, "template")
                            && is_html(d, script, "script") =>
                    {
                        Step::Script(script)
                    }
                    _ => Step::Done,
                }
            }
            _ => Step::Done,
        }
    }

    fn in_table(&mut self, d: &mut Dom, token: Token) -> Step {
        match &token {
            Token::Whitespace(_) | Token::Text(_) | Token::Null
                if self.current_is_any(d, &["table", "tbody", "template", "tfoot", "thead", "tr"]) =>
            {
                self.pending_table_text.clear();
                self.orig_mode = self.mode;
                self.mode = Mode::InTableText;
                return Step::Reprocess(token);
            }
            Token::Comment(c) => {
                self.insert_comment(d, c);
                return Step::Done;
            }
            Token::Doctype(_) => return Step::Done,
            Token::StartTag(t) => match t.name.as_str() {
                "caption" => {
                    self.clear_stack_back_to(d, &["table", "template", "html"]);
                    self.afe.push(FormatEntry::Marker);
                    self.insert_html(d, t);
                    self.mode = Mode::InCaption;
                    return Step::Done;
                }
                "colgroup" => {
                    self.clear_stack_back_to(d, &["table", "template", "html"]);
                    self.insert_html(d, t);
                    self.mode = Mode::InColumnGroup;
                    return Step::Done;
                }
                "col" => {
                    self.clear_stack_back_to(d, &["table", "template", "html"]);
                    self.insert_html(d, &Tag::named("colgroup"));
                    self.mode = Mode::InColumnGroup;
                    return Step::Reprocess(token);
                }
                "tbody" | "tfoot" | "thead" => {
                    self.clear_stack_back_to(d, &["table", "template", "html"]);
                    self.insert_html(d, t);
                    self.mode = Mode::InTableBody;
                    return Step::Done;
                }
                "td" | "th" | "tr" => {
                    self.clear_stack_back_to(d, &["table", "template", "html"]);
                    self.insert_html(d, &Tag::named("tbody"));
                    self.mode = Mode::InTableBody;
                    return Step::Reprocess(token);
                }
                "table" => {
                    if !self.in_scope(d, &["table"], Scope::Table) {
                        return Step::Done;
                    }
                    self.pop_until(d, &["table"]);
                    self.reset_insertion_mode(d);
                    return Step::Reprocess(token);
                }
                "style" | "script" | "template" => return self.in_head(d, token),
                "input" if t.attr("type").is_some_and(|v| v.eq_ignore_ascii_case("hidden")) => {
                    self.insert_html(d, t);
                    self.pop(d);
                    return Step::Done;
                }
                "form" => {
                    if self.form.is_none() && !self.has_open(d, "template") {
                        self.form = Some(self.insert_html(d, t));
                        self.pop(d);
                    }
                    return Step::Done;
                }
                _ => {}
            },
            Token::EndTag(t) => match t.name.as_str() {
                "table" => {
                    if self.in_scope(d, &["table"], Scope::Table) {
                        self.pop_until(d, &["table"]);
                        self.reset_insertion_mode(d);
                    }
                    return Step::Done;
                }
                "body" | "caption" | "col" | "colgroup" | "html" | "tbody" | "td" | "tfoot" | "th" | "thead"
                | "tr" => return Step::Done,
                "template" => return self.in_head(d, token),
                _ => {}
            },
            Token::Eof => return self.in_body(d, token),
            _ => {}
        }
        self.in_body_fostered(d, token)
    }

    /// The "anything else" of the table modes: the rules for "in body" with
    /// foster parenting on.
    fn in_body_fostered(&mut self, d: &mut Dom, token: Token) -> Step {
        self.foster_parenting = true;
        let step = self.in_body(d, token);
        self.foster_parenting = false;
        step
    }

    fn in_table_text(&mut self, d: &mut Dom, token: Token) -> Step {
        match token {
            Token::Null => Step::Done,
            Token::Whitespace(s) => {
                self.pending_table_text.push((s, false));
                Step::Done
            }
            Token::Text(s) => {
                self.pending_table_text.push((s, true));
                Step::Done
            }
            token => {
                let pending = std::mem::take(&mut self.pending_table_text);
                let foster = pending.iter().any(|(_, non_ws)| *non_ws);
                for (text, non_ws) in pending {
                    if self.over_node_limit(d) {
                        self.node_limit_exceeded = true;
                        break;
                    }
                    if foster {
                        let token = if non_ws { Token::Text(text) } else { Token::Whitespace(text) };
                        self.in_body_fostered(d, token);
                    } else {
                        self.insert_text(d, &text);
                    }
                }
                self.mode = self.orig_mode;
                Step::Reprocess(token)
            }
        }
    }

    fn close_caption(&mut self, d: &mut Dom) -> bool {
        if !self.in_scope(d, &["caption"], Scope::Table) {
            return false;
        }
        self.generate_implied_end_tags(d, None);
        self.pop_until(d, &["caption"]);
        self.clear_afe_to_marker();
        self.mode = Mode::InTable;
        true
    }

    fn in_caption(&mut self, d: &mut Dom, token: Token) -> Step {
        match &token {
            Token::EndTag(t) if t.name == "caption" => {
                self.close_caption(d);
                Step::Done
            }
            Token::StartTag(t)
                if matches!(
                    t.name.as_str(),
                    "caption" | "col" | "colgroup" | "tbody" | "td" | "tfoot" | "th" | "thead" | "tr"
                ) =>
            {
                if self.close_caption(d) {
                    Step::Reprocess(token)
                } else {
                    Step::Done
                }
            }
            Token::EndTag(t) if t.name == "table" => {
                if self.close_caption(d) {
                    Step::Reprocess(token)
                } else {
                    Step::Done
                }
            }
            Token::EndTag(t)
                if matches!(
                    t.name.as_str(),
                    "body" | "col" | "colgroup" | "html" | "tbody" | "td" | "tfoot" | "th" | "thead" | "tr"
                ) =>
            {
                Step::Done
            }
            _ => self.in_body(d, token),
        }
    }

    fn in_column_group(&mut self, d: &mut Dom, token: Token) -> Step {
        match &token {
            Token::Whitespace(s) => {
                self.insert_text(d, s);
                return Step::Done;
            }
            Token::Comment(c) => {
                self.insert_comment(d, c);
                return Step::Done;
            }
            Token::Doctype(_) => return Step::Done,
            Token::StartTag(t) => match t.name.as_str() {
                "html" => return self.in_body(d, token),
                "col" => {
                    self.insert_html(d, t);
                    self.pop(d);
                    return Step::Done;
                }
                "template" => return self.in_head(d, token),
                _ => {}
            },
            Token::EndTag(t) => match t.name.as_str() {
                "colgroup" => {
                    if self.current_is(d, "colgroup") {
                        self.pop(d);
                        self.mode = Mode::InTable;
                    }
                    return Step::Done;
                }
                "col" => return Step::Done,
                "template" => return self.in_head(d, token),
                _ => {}
            },
            Token::Eof => return self.in_body(d, token),
            _ => {}
        }
        if !self.current_is(d, "colgroup") {
            return Step::Done;
        }
        self.pop(d);
        self.mode = Mode::InTable;
        Step::Reprocess(token)
    }

    fn in_table_body(&mut self, d: &mut Dom, token: Token) -> Step {
        const CONTEXT: [&str; 5] = ["tbody", "tfoot", "thead", "template", "html"];
        match &token {
            Token::StartTag(t) => match t.name.as_str() {
                "tr" => {
                    self.clear_stack_back_to(d, &CONTEXT);
                    self.insert_html(d, t);
                    self.mode = Mode::InRow;
                    return Step::Done;
                }
                "th" | "td" => {
                    self.clear_stack_back_to(d, &CONTEXT);
                    self.insert_html(d, &Tag::named("tr"));
                    self.mode = Mode::InRow;
                    return Step::Reprocess(token);
                }
                "caption" | "col" | "colgroup" | "tbody" | "tfoot" | "thead" => {
                    if !self.in_scope(d, &TABLE_SECTIONS, Scope::Table) {
                        return Step::Done;
                    }
                    self.clear_stack_back_to(d, &CONTEXT);
                    self.pop(d);
                    self.mode = Mode::InTable;
                    return Step::Reprocess(token);
                }
                _ => {}
            },
            Token::EndTag(t) => match t.name.as_str() {
                "tbody" | "tfoot" | "thead" => {
                    if self.in_scope(d, &[t.name.as_str()], Scope::Table) {
                        self.clear_stack_back_to(d, &CONTEXT);
                        self.pop(d);
                        self.mode = Mode::InTable;
                    }
                    return Step::Done;
                }
                "table" => {
                    if !self.in_scope(d, &TABLE_SECTIONS, Scope::Table) {
                        return Step::Done;
                    }
                    self.clear_stack_back_to(d, &CONTEXT);
                    self.pop(d);
                    self.mode = Mode::InTable;
                    return Step::Reprocess(token);
                }
                "body" | "caption" | "col" | "colgroup" | "html" | "td" | "th" | "tr" => return Step::Done,
                _ => {}
            },
            _ => {}
        }
        self.in_table(d, token)
    }

    fn close_row(&mut self, d: &mut Dom) -> bool {
        if !self.in_scope(d, &["tr"], Scope::Table) {
            return false;
        }
        self.clear_stack_back_to(d, &["tr", "template", "html"]);
        self.pop(d);
        self.mode = Mode::InTableBody;
        true
    }

    fn in_row(&mut self, d: &mut Dom, token: Token) -> Step {
        match &token {
            Token::StartTag(t) => match t.name.as_str() {
                "th" | "td" => {
                    self.clear_stack_back_to(d, &["tr", "template", "html"]);
                    self.insert_html(d, t);
                    self.mode = Mode::InCell;
                    self.afe.push(FormatEntry::Marker);
                    return Step::Done;
                }
                "caption" | "col" | "colgroup" | "tbody" | "tfoot" | "thead" | "tr" => {
                    return if self.close_row(d) { Step::Reprocess(token) } else { Step::Done };
                }
                _ => {}
            },
            Token::EndTag(t) => match t.name.as_str() {
                "tr" => {
                    self.close_row(d);
                    return Step::Done;
                }
                "table" => {
                    return if self.close_row(d) { Step::Reprocess(token) } else { Step::Done };
                }
                "tbody" | "tfoot" | "thead" => {
                    if !self.in_scope(d, &[t.name.as_str()], Scope::Table) {
                        return Step::Done;
                    }
                    return if self.close_row(d) { Step::Reprocess(token) } else { Step::Done };
                }
                "body" | "caption" | "col" | "colgroup" | "html" | "td" | "th" => return Step::Done,
                _ => {}
            },
            _ => {}
        }
        self.in_table(d, token)
    }

    fn close_cell(&mut self, d: &mut Dom) {
        self.generate_implied_end_tags(d, None);
        self.pop_until(d, &["td", "th"]);
        self.clear_afe_to_marker();
        self.mode = Mode::InRow;
    }

    fn in_cell(&mut self, d: &mut Dom, token: Token) -> Step {
        match &token {
            Token::EndTag(t) => match t.name.as_str() {
                "td" | "th" => {
                    if self.in_scope(d, &[t.name.as_str()], Scope::Table) {
                        self.generate_implied_end_tags(d, None);
                        self.pop_until(d, &[t.name.as_str()]);
                        self.clear_afe_to_marker();
                        self.mode = Mode::InRow;
                    }
                    return Step::Done;
                }
                "body" | "caption" | "col" | "colgroup" | "html" => return Step::Done,
                "table" | "tbody" | "tfoot" | "thead" | "tr" => {
                    if !self.in_scope(d, &[t.name.as_str()], Scope::Table) {
                        return Step::Done;
                    }
                    self.close_cell(d);
                    return Step::Reprocess(token);
                }
                _ => {}
            },
            Token::StartTag(t)
                if matches!(
                    t.name.as_str(),
                    "caption" | "col" | "colgroup" | "tbody" | "td" | "tfoot" | "th" | "thead" | "tr"
                ) =>
            {
                if !self.in_scope(d, &["td", "th"], Scope::Table) {
                    return Step::Done;
                }
                self.close_cell(d);
                return Step::Reprocess(token);
            }
            _ => {}
        }
        self.in_body(d, token)
    }

    fn close_select(&mut self, d: &mut Dom) -> bool {
        if !self.in_scope(d, &["select"], Scope::Select) {
            return false;
        }
        self.pop_until(d, &["select"]);
        self.reset_insertion_mode(d);
        true
    }

    fn in_select(&mut self, d: &mut Dom, token: Token) -> Step {
        match &token {
            Token::Whitespace(s) | Token::Text(s) => self.insert_text(d, s),
            Token::Comment(c) => self.insert_comment(d, c),
            Token::StartTag(t) => match t.name.as_str() {
                "html" => return self.in_body(d, token),
                "option" => {
                    if self.current_is(d, "option") {
                        self.pop(d);
                    }
                    self.insert_html(d, t);
                }
                "optgroup" | "hr" => {
                    if self.current_is(d, "option") {
                        self.pop(d);
                    }
                    if self.current_is(d, "optgroup") {
                        self.pop(d);
                    }
                    self.insert_html(d, t);
                    if t.name == "hr" {
                        self.pop(d);
                    }
                }
                "select" => {
                    self.close_select(d);
                }
                "input" | "keygen" | "textarea" => {
                    if self.close_select(d) {
                        return Step::Reprocess(token);
                    }
                }
                "script" | "template" => return self.in_head(d, token),
                _ => {}
            },
            Token::EndTag(t) => match t.name.as_str() {
                "optgroup" => {
                    let len = self.open.len();
                    if len >= 2 && self.current_is(d, "option") && is_html(d, self.open[len - 2], "optgroup") {
                        self.pop(d);
                    }
                    if self.current_is(d, "optgroup") {
                        self.pop(d);
                    }
                }
                "option" => {
                    if self.current_is(d, "option") {
                        self.pop(d);
                    }
                }
                "select" => {
                    self.close_select(d);
                }
                "template" => return self.in_head(d, token),
                _ => {}
            },
            Token::Eof => return self.in_body(d, token),
            Token::Null | Token::Doctype(_) => {}
        }
        Step::Done
    }

    fn in_select_in_table(&mut self, d: &mut Dom, token: Token) -> Step {
        const TABLE_PARTS: [&str; 8] = ["caption", "table", "tbody", "tfoot", "thead", "tr", "td", "th"];
        match &token {
            Token::StartTag(t) if TABLE_PARTS.contains(&t.name.as_str()) => {
                self.pop_until(d, &["select"]);
                self.reset_insertion_mode(d);
                Step::Reprocess(token)
            }
            Token::EndTag(t) if TABLE_PARTS.contains(&t.name.as_str()) => {
                if !self.in_scope(d, &[t.name.as_str()], Scope::Table) {
                    return Step::Done;
                }
                self.pop_until(d, &["select"]);
                self.reset_insertion_mode(d);
                Step::Reprocess(token)
            }
            _ => self.in_select(d, token),
        }
    }

    fn in_template(&mut self, d: &mut Dom, token: Token) -> Step {
        let mode = match &token {
            Token::Whitespace(_) | Token::Text(_) | Token::Null | Token::Comment(_) | Token::Doctype(_) => {
                return self.in_body(d, token);
            }
            Token::StartTag(t) => match t.name.as_str() {
                "base" | "basefont" | "bgsound" | "link" | "meta" | "noframes" | "script" | "style" | "template"
                | "title" => return self.in_head(d, token),
                "caption" | "colgroup" | "tbody" | "tfoot" | "thead" => Mode::InTable,
                "col" => Mode::InColumnGroup,
                "tr" => Mode::InTableBody,
                "td" | "th" => Mode::InRow,
                _ => Mode::InBody,
            },
            Token::EndTag(t) => {
                if t.name == "template" {
                    return self.in_head(d, token);
                }
                return Step::Done;
            }
            Token::Eof => {
                if !self.has_open(d, "template") {
                    self.stop();
                    return Step::Done;
                }
                self.pop_until(d, &["template"]);
                self.clear_afe_to_marker();
                self.template_modes.pop();
                self.reset_insertion_mode(d);
                return Step::Reprocess(token);
            }
        };
        self.template_modes.pop();
        self.template_modes.push(mode);
        self.mode = mode;
        Step::Reprocess(token)
    }

    fn after_body(&mut self, d: &mut Dom, token: Token) -> Step {
        match &token {
            Token::Whitespace(_) => return self.in_body(d, token),
            Token::Comment(c) => {
                if let Some(&root) = self.open.first() {
                    self.append_comment(d, root, c);
                }
                return Step::Done;
            }
            Token::Doctype(_) => return Step::Done,
            Token::StartTag(t) if t.name == "html" => return self.in_body(d, token),
            Token::EndTag(t) if t.name == "html" => {
                if self.context.is_none() {
                    self.mode = Mode::AfterAfterBody;
                }
                return Step::Done;
            }
            Token::Eof => {
                self.stop();
                return Step::Done;
            }
            _ => {}
        }
        self.mode = Mode::InBody;
        Step::Reprocess(token)
    }

    fn in_frameset(&mut self, d: &mut Dom, token: Token) -> Step {
        match &token {
            Token::Whitespace(s) => self.insert_text(d, s),
            Token::Comment(c) => self.insert_comment(d, c),
            Token::StartTag(t) => match t.name.as_str() {
                "html" => return self.in_body(d, token),
                "frameset" => {
                    self.insert_html(d, t);
                }
                "frame" => {
                    self.insert_html(d, t);
                    self.pop(d);
                }
                "noframes" => return self.in_head(d, token),
                _ => {}
            },
            Token::EndTag(t) if t.name == "frameset" => {
                if self.open.len() > 1 {
                    self.pop(d);
                    if self.context.is_none() && !self.current_is(d, "frameset") {
                        self.mode = Mode::AfterFrameset;
                    }
                }
            }
            Token::Eof => self.stop(),
            _ => {}
        }
        Step::Done
    }

    fn after_frameset(&mut self, d: &mut Dom, token: Token) -> Step {
        match &token {
            Token::Whitespace(s) => self.insert_text(d, s),
            Token::Comment(c) => self.insert_comment(d, c),
            Token::StartTag(t) if t.name == "html" => return self.in_body(d, token),
            Token::StartTag(t) if t.name == "noframes" => return self.in_head(d, token),
            Token::EndTag(t) if t.name == "html" => self.mode = Mode::AfterAfterFrameset,
            Token::Eof => self.stop(),
            _ => {}
        }
        Step::Done
    }

    fn after_after_body(&mut self, d: &mut Dom, token: Token) -> Step {
        match &token {
            Token::Comment(c) => {
                self.append_comment(d, self.doc, c);
                Step::Done
            }
            Token::Doctype(_) | Token::Whitespace(_) => self.in_body(d, token),
            Token::StartTag(t) if t.name == "html" => self.in_body(d, token),
            Token::Eof => {
                self.stop();
                Step::Done
            }
            _ => {
                self.mode = Mode::InBody;
                Step::Reprocess(token)
            }
        }
    }

    fn after_after_frameset(&mut self, d: &mut Dom, token: Token) -> Step {
        match &token {
            Token::Comment(c) => {
                self.append_comment(d, self.doc, c);
                Step::Done
            }
            Token::Doctype(_) | Token::Whitespace(_) => self.in_body(d, token),
            Token::StartTag(t) if t.name == "html" => self.in_body(d, token),
            Token::StartTag(t) if t.name == "noframes" => self.in_head(d, token),
            Token::Eof => {
                self.stop();
                Step::Done
            }
            _ => Step::Done,
        }
    }

    // ----- foreign content -----

    /// Pops foreign elements until HTML rules apply again.
    fn leave_foreign_content(&mut self, d: &Dom) {
        while let Some(e) = self.current().and_then(|n| d.element_data(n)) {
            if e.ns == Html || is_mathml_text_integration_point(e) || is_html_integration_point(e) {
                break;
            }
            self.pop(d);
        }
    }

    fn foreign_content(&mut self, d: &mut Dom, token: Token) -> Step {
        match token {
            Token::Null => self.insert_text(d, "\u{FFFD}"),
            Token::Whitespace(s) => self.insert_text(d, &s),
            Token::Text(s) => {
                self.insert_text(d, &s);
                self.frameset_ok = false;
            }
            Token::Comment(c) => self.insert_comment(d, &c),
            Token::Doctype(_) | Token::Eof => {}
            Token::StartTag(tag) => {
                if is_foreign_breakout(&tag) {
                    self.leave_foreign_content(d);
                    return self.html_step(d, self.mode, Token::StartTag(tag));
                }
                let ns = self
                    .adjusted_current()
                    .and_then(|n| d.element_data(n))
                    .map_or(Html, |e| e.ns);
                self.insert_element(d, &tag, ns);
                if tag.self_closing {
                    self.pop(d);
                }
            }
            Token::EndTag(tag) => {
                if tag.name == "br" || tag.name == "p" {
                    self.leave_foreign_content(d);
                    return self.html_step(d, self.mode, Token::EndTag(tag));
                }
                let mut i = self.open.len().saturating_sub(1);
                loop {
                    if i == 0 {
                        break;
                    }
                    let matches = d
                        .element_data(self.open[i])
                        .is_some_and(|e| e.tag.eq_ignore_ascii_case(&tag.name));
                    if matches {
                        self.pop_to_len(d, i);
                        break;
                    }
                    i -= 1;
                    if d.element_data(self.open[i]).is_some_and(|e| e.ns == Html) {
                        return self.html_step(d, self.mode, Token::EndTag(tag));
                    }
                }
            }
        }
        Step::Done
    }
}
