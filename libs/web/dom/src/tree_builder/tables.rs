//! Static lookup tables and element-category predicates for HTML tree
//! construction (WHATWG HTML §13.2.4, §13.2.6.4.1, §13.2.6.5).

use crate::node::{AttrNamespace, ElementData, Namespace, NodeId, QuirksMode};
use crate::tokenizer::{Doctype, Tag};
use crate::tree::Dom;

use super::Scope;
use Namespace::{Html, MathMl, Svg};

pub(super) const HEADINGS: [&str; 6] = ["h1", "h2", "h3", "h4", "h5", "h6"];
pub(super) const TABLE_SECTIONS: [&str; 3] = ["tbody", "tfoot", "thead"];

pub(super) fn is_html(d: &Dom, node: NodeId, tag: &str) -> bool {
    d.is_element(node, Html, tag)
}

pub(super) fn is_html_any(d: &Dom, node: NodeId, tags: &[&str]) -> bool {
    d.element_data(node).is_some_and(|e| e.ns == Html && tags.contains(&e.tag.as_str()))
}

pub(super) fn is_scope_boundary(e: &ElementData, scope: Scope) -> bool {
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
pub(super) fn is_special(e: &ElementData) -> bool {
    let tag = e.tag.as_str();
    match e.ns {
        Html => matches!(
            tag,
            "address" | "applet" | "area" | "article" | "aside" | "base" | "basefont" | "bgsound"
                | "blockquote" | "body" | "br" | "button" | "caption" | "center" | "col" | "colgroup"
                | "dd" | "details" | "dialog" | "dir" | "div" | "dl" | "dt" | "embed" | "fieldset" | "figcaption"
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

pub(super) fn is_mathml_text_integration_point(e: &ElementData) -> bool {
    e.ns == MathMl && matches!(e.tag.as_str(), "mi" | "mo" | "mn" | "ms" | "mtext")
}

pub(super) fn is_html_integration_point(e: &ElementData) -> bool {
    match e.ns {
        Svg => matches!(e.tag.as_str(), "foreignObject" | "desc" | "title"),
        MathMl => {
            e.tag == "annotation-xml"
                && e.attr_ns(AttrNamespace::None, "encoding").is_some_and(|v| {
                    v.eq_ignore_ascii_case("text/html") || v.eq_ignore_ascii_case("application/xhtml+xml")
                })
        }
        Html => false,
    }
}

/// A start tag that ends foreign content and returns to HTML.
pub(super) fn is_foreign_breakout(tag: &Tag) -> bool {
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
pub(super) fn svg_tag_name(lower: &str) -> Option<&'static str> {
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
pub(super) fn svg_attr_name(lower: &str) -> Option<&'static str> {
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

pub(super) fn foreign_attr_namespace(name: &str) -> AttrNamespace {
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
pub(super) fn quirks_from_doctype(doctype: &Doctype) -> QuirksMode {
    let (public, system) = (doctype.public_id.as_deref(), doctype.system_id.as_deref());
    let starts = |id: &str, prefix: &str| {
        id.as_bytes().get(..prefix.len()).is_some_and(|head| head.eq_ignore_ascii_case(prefix.as_bytes()))
    };
    let html4 = |p: &str| {
        starts(p, "-//w3c//dtd html 4.01 frameset//") || starts(p, "-//w3c//dtd html 4.01 transitional//")
    };
    if doctype.force_quirks || doctype.name.as_deref() != Some("html") {
        return QuirksMode::Quirks;
    }
    if system.is_some_and(|s| s.eq_ignore_ascii_case("http://www.ibm.com/data/dtd/v11/ibmxhtml1-transitional.dtd")) {
        return QuirksMode::Quirks;
    }
    if let Some(p) = public {
        if ["-//w3o//dtd w3 html strict 3.0//en//", "-/w3c/dtd html 4.0 transitional/en", "html"].iter().any(|id| p.eq_ignore_ascii_case(id))
            || QUIRKS_PUBLIC_PREFIXES.iter().any(|prefix| starts(p, prefix))
            || (system.is_none() && html4(p))
        {
            return QuirksMode::Quirks;
        }
        if starts(p, "-//w3c//dtd xhtml 1.0 frameset//")
            || starts(p, "-//w3c//dtd xhtml 1.0 transitional//")
            || (system.is_some() && html4(p))
        {
            return QuirksMode::LimitedQuirks;
        }
    }
    QuirksMode::NoQuirks
}

pub(super) fn same_attrs(a: &Tag, b: &Tag) -> bool {
    a.attrs.len() == b.attrs.len() && a.attrs.iter().all(|attr| b.attrs.contains(attr))
}

