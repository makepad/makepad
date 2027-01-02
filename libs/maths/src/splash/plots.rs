//! Pictures: functions over ranges as the plots take them, options as an object, primitives and their styles.

use super::library::{bad, Call};
use super::value;
use super::with_symbols;
use crate::error::Result;
use crate::expr::arith::{negate, plus, times};
use crate::expr::{Expr, SymId};
use crate::syntax::names;
use makepad_script::*;

type Answer = Result<ScriptValue>;

/// Styles without a value.
pub(super) const STYLES: [&str; 5] = ["Thick", "Thin", "Dashed", "Dotted", "DotDashed"];

/// Primitives, directives and parts of pictures: their calls are terms that a picture reads.
const PARTS: &[&str] = &[
    "Point", "Line", "Arrow", "Polygon", "Triangle", "BezierCurve", "Circle", "Disk", "Rectangle", "Text", "Locator", "Inset", "Sphere", "Cuboid", "Cylinder", "Cone",
    "Tube", "RGBColor", "Hue", "Opacity", "Thickness", "AbsoluteThickness", "PointSize", "AbsolutePointSize", "Dashing", "FontSize", "EdgeForm", "FaceForm", "Directive",
    "Style", "Raster", "GeoMarker", "GeoDisk", "GeoPolygon", "SoundNote",
];

/// Options whose values are texts to show.
const TEXTS: &[&str] = &["PlotLabel", "AxesLabel", "PlotLegends", "ChartLabels", "ChartLegends", "VertexLabels", "GeoLabels", "TableHeadings", "Ticks", "FrameTicks", "Method"];

/// Builtins whose last argument is data also where it is an object.
fn takes_data(head: &str) -> bool {
    matches!(head, "Lookup" | "Join" | "Append" | "Prepend" | "KeyExistsQ" | "Keys" | "Values" | "Dataset" | "Equal" | "Unequal" | "Union" | "Intersection" | "Complement")
}

/// Builtins where a pair `[a, b]` is an edge, or a label with its weight.
fn takes_pairs(head: &str) -> bool {
    matches!(head, "GraphPlot" | "GraphPlot3D" | "Graph" | "SubstitutionSystem" | "Association")
        || head.contains("Graph") && !matches!(head, "GraphicsRow" | "GraphicsColumn" | "GraphicsGrid" | "Graphics" | "Graphics3D" | "GeoGraphics" | "GridGraph" | "CompleteGraph" | "RandomGraph" | "PathGraph")
        || matches!(head, "VertexList" | "EdgeList" | "VertexCount" | "EdgeCount" | "AdjacencyMatrix" | "IncidenceMatrix" | "KirchhoffMatrix" | "VertexDegree" | "VertexOutDegree" | "VertexInDegree"
            | "ConnectedComponents" | "WeaklyConnectedComponents" | "FindShortestPath" | "FindSpanningTree" | "TopologicalSort" | "PageRankCentrality" | "BetweennessCentrality" | "ClusteringCoefficient")
}

/// Builtins some of whose texts are names of theirs: `"brians_brain"`.
fn takes_names(head: &str) -> bool {
    matches!(head, "CellularAutomaton" | "HypergraphEvolve" | "ColorData" | "Norm" | "Histogram" | "HistogramList" | "CityData")
}

fn rule(name: &str, value: Expr) -> Expr {
    Expr::rule(Expr::sym(name), value)
}

/// A pair as a rule, in a list of pairs.
fn paired(e: Expr) -> Expr {
    let pair = |e: &Expr| match e.items().as_deref() {
        Some([a, b]) if !a.is_list() && !b.is_list() => Expr::rule(a.clone(), b.clone()),
        _ => e.clone(),
    };
    match e.items() {
        Some(items) if items.iter().any(|i| i.is_list()) => Expr::list(items.iter().map(pair).collect::<Vec<_>>()),
        _ => e,
    }
}

/// The arguments of a builtin; an object at the end is its options.
pub(super) fn with_options(c: &mut Call, head: &'static str) -> Result<Vec<Expr>> {
    let mut args = Vec::with_capacity(c.args.len());
    let last = c.args.len().wrapping_sub(1);
    for i in 0..c.args.len() {
        let v = c.args[i];
        if i > 0 && i == last && c.is_record(v) && !takes_data(head) {
            args.extend(options(c, head, v)?);
            continue;
        }
        let mut e = c.expr(v)?;
        if i == 0 && takes_pairs(head) {
            e = paired(e);
        }
        if head == "MusicalScore" && i == 0 {
            e = e.replace_sym(SymId::new("Null"), &Expr::sym("None"));
        }
        if let (Expr::Str(s), true) = (&e, takes_names(head)) {
            e = match &**s {
                "automatic" => Expr::sym("Automatic"),
                "pdf" => Expr::string("PDF"),
                s => Expr::string(&names::camel(s)),
            };
        }
        // `(a..b)` as the ends of an interval or a number line.
        if let Some(("Span" | "SpanTo", [a, b, step @ ..])) = e.as_call() {
            e = if head == "Range" || step.len() == 1 { c.apply("Range", [&[a.clone(), b.clone()], step].concat())? } else { Expr::list([a.clone(), b.clone()]) };
        }
        args.push(e);
    }
    Ok(args)
}

/// The option an object's field names.
fn option_name(head: &str, field: &str) -> String {
    match field {
        "range" => "PlotRange",
        "grid" => "GridLines",
        "aspect" => "AspectRatio",
        "label" | "title" => "PlotLabel",
        "legends" | "legend" => "PlotLegends",
        "labels" => "AxesLabel",
        "scale" | "scales" => "ScalingFunctions",
        "points" => match head {
            "StreamPlot" => "StreamPoints",
            "VectorPlot" => "VectorPoints",
            _ => "PlotPoints",
        },
        "style" => style_option(head),
        "midi" => "MIDI",
        _ => return names::camel(field),
    }
    .into()
}

/// The option that has the style of what a plot draws.
fn style_option(head: &str) -> &'static str {
    match head {
        "ContourPlot" | "ContourPlot3D" => "ContourStyle",
        "VectorPlot" => "VectorStyle",
        "StreamPlot" => "StreamStyle",
        "GraphPlot" | "GraphPlot3D" => "EdgeStyle",
        "BarChart" | "PieChart" | "Histogram" | "TreemapChart" => "ChartStyle",
        _ => "PlotStyle",
    }
}

/// An option's value as the plots read it.
fn option_value(c: &mut Call, name: &str, v: ScriptValue) -> Result<Expr> {
    if v.is_nil() {
        return Ok(Expr::sym("None"));
    }
    let e = c.expr(v)?;
    Ok(option_term(name, e))
}

fn option_term(name: &str, e: Expr) -> Expr {
    let is_text = TEXTS.contains(&name);
    if let Some([of, value]) = e.args_of("Rule") {
        return Expr::rule(of.clone(), option_term(name, value.clone()));
    }
    match &e {
        Expr::Bool(true) if matches!(name, "GridLines" | "PolarGridLines" | "VertexLabels" | "PlotMarkers" | "GeoLabels" | "Ticks" | "ContourLabels") => Expr::sym("Automatic"),
        Expr::Bool(true) if name == "PlotLegends" => Expr::string("Expressions"),
        Expr::Bool(false) if matches!(name, "Mesh" | "PlotLegends" | "Ticks" | "Filling" | "VertexLabels" | "PlotMarkers" | "BoundaryStyle" | "ContourStyle" | "PolarGridLines") => Expr::sym("None"),
        Expr::Str(s) => match &**s {
            "none" | "automatic" | "all" => Expr::sym(&names::camel(s)),
            "axis" | "bottom" | "top" | "full" if name == "Filling" => Expr::sym(&names::camel(s)),
            "expressions" if name == "PlotLegends" => Expr::string("Expressions"),
            _ if is_text => e.clone(),
            _ => Expr::string(&names::camel(s)),
        },
        // Which curve is filled to where, which value has which colour.
        Expr::Assoc(pairs) => Expr::list(
            pairs
                .iter()
                .map(|(k, v)| {
                    let key = match k {
                        Expr::Str(s) => crate::syntax::formula(s).unwrap_or_else(|_| k.clone()),
                        _ => k.clone(),
                    };
                    let v = if name == "Filling" && v.as_i64().is_some() { Expr::list([v.clone()]) } else { option_term(name, v.clone()) };
                    Expr::rule(key, v)
                })
                .collect::<Vec<_>>(),
        ),
        _ => match (e.as_call(), e.items()) {
            (Some(("Span" | "SpanTo", [a, b, ..])), _) => Expr::list([a.clone(), b.clone()]),
            (_, Some(items)) if name == "ColorRules" => paired(Expr::list(items.into_owned())),
            // `[[1, [2]], [3, "axis"]]`: a curve, and what the area under it ends at.
            (_, Some(items)) if name == "Filling" && items.iter().any(Expr::is_list) => Expr::list(
                items
                    .iter()
                    .map(|i| match i.items().as_deref() {
                        Some([curve, to]) => Expr::rule(curve.clone(), option_term(name, to.clone())),
                        _ => i.clone(),
                    })
                    .collect::<Vec<_>>(),
            ),
            (_, Some(items)) if items.iter().any(|i| matches!(i, Expr::Str(_) | Expr::Call(..) | Expr::Assoc(_)) || i.is_sym("Null")) => {
                Expr::list(items.iter().map(|i| if i.is_sym("Null") { Expr::sym("None") } else { option_term(name, i.clone()) }).collect::<Vec<_>>())
            }
            _ => e,
        },
    }
}

/// Style fields of an object as directives: `color`, `opacity`, `width`, `dash`, `size`, `fill`, `edge`, `font_size`.
fn directive(c: &mut Call, field: &str, v: ScriptValue) -> Result<Option<Expr>> {
    let head = match field {
        "opacity" => "Opacity",
        "width" => "AbsoluteThickness",
        "size" => "AbsolutePointSize",
        "font_size" => "FontSize",
        "dash" => "Dashing",
        "edge" => "EdgeForm",
        "fill" => "FaceForm",
        "color" => return c.expr(v).map(Some),
        _ => return Ok(None),
    };
    let mut e = option_value(c, head, v)?;
    if head == "Dashing" && matches!(e, Expr::Bool(_)) {
        return Ok(Some(if e == Expr::Bool(true) { Expr::sym("Dashed") } else { Expr::call("Dashing", [Expr::list([])]) }));
    }
    if matches!(head, "EdgeForm" | "FaceForm") && e == Expr::Bool(false) {
        e = Expr::sym("None");
    }
    Ok(Some(Expr::call(head, [e])))
}

/// `{range: 0..1, color: #4cc9f0}` as the rules a builtin takes.
pub(super) fn options(c: &mut Call, head: &str, v: ScriptValue) -> Result<Vec<Expr>> {
    let Some(o) = v.as_object().filter(|_| c.is_record(v)) else {
        let e = c.expr(v)?;
        return bad(format!("`{e}` is no option: write an object such as {{grid: true}}"));
    };
    let mut out = Vec::new();
    let (mut style, mut colors) = (Vec::new(), None);
    let draws = head.contains("Plot") || head.ends_with("Chart") || head == "Histogram";
    for (field, v) in value::fields(c.heap(), o) {
        if field == "colors" && draws {
            colors = Some(c.expr(v)?);
            continue;
        }
        if draws {
            // A map of colours is no style.
            if field == "color" && (c.is_function(v) || matches!(c.expr(v), Ok(Expr::Str(_)))) {
                out.push(rule("ColorFunction", option_value(c, "ColorFunction", v)?));
                continue;
            }
            if let Some(d) = directive(c, &field, v)? {
                style.push(d);
                continue;
            }
        }
        let name = option_name(head, &field);
        let value = option_value(c, &name, v)?;
        out.push(rule(&name, value));
    }
    let of = style_option(head);
    match colors.as_ref().and_then(|e| e.items()) {
        // Each curve its colour, with what they share.
        Some(each) if of != "ChartStyle" => {
            let each = each.iter().map(|e| Expr::call("Directive", std::iter::once(e.clone()).chain(style.iter().cloned()).collect::<Vec<_>>()));
            out.push(rule(of, Expr::list(each.collect::<Vec<_>>())));
        }
        Some(each) => out.push(rule(of, Expr::list(each.into_owned()))),
        None if !style.is_empty() => out.push(rule(of, if of == "ChartStyle" { Expr::list(style) } else { Expr::call("Directive", style) })),
        None => {}
    }
    Ok(out)
}

/// Evaluates a picture with the numbers of the texts as values of their names.
fn draw(c: &mut Call, head: &str, args: Vec<Expr>) -> Result<Expr> {
    if c.shared.holding.get() {
        return Ok(Expr::call(head, args));
    }
    let values = c.shared.values();
    c.with_env(|env| values.during(env, |env| env.apply(&Expr::sym(head), args)))
}

/// The variables of the functions among the first argument, for which no number stands.
fn own_variables(c: &Call, v: ScriptValue) -> Vec<SymId> {
    if c.is_function(v) {
        return super::parameters(c.vm, v);
    }
    let items = v.as_array().map(|a| value::array_values(c.heap(), a)).unwrap_or_default();
    items.into_iter().flat_map(|v| own_variables(c, v)).collect()
}

/// A plot of functions over ranges.
pub(super) fn plot(c: &mut Call, head: &'static str) -> Answer {
    let is_complex = matches!(head, "ComplexPlot" | "ComplexPlot3D");
    let mut probe = c.probe();
    if is_complex {
        probe.truncate(1);
    }
    let own = own_variables(c, c.at(0));
    let (shared, args) = (c.shared, c.args.clone());
    let held = with_symbols(c.vm, shared, &own, true, |vm| Call { vm, shared, args }.held(&probe, false));
    let held = match held {
        Ok(held) => held,
        Err(error) if error.is_stop() => return Err(error),
        // A function that needs the values, to loop so often or to choose by them.
        Err(_) => c.held(&probe, false)?,
    };
    let mut args = vec![held.body.clone()];
    let mut ranges: Vec<(Expr, Expr)> = Vec::new();
    let mut i = held.next;
    while i < c.args.len() {
        let v = c.args[i];
        if let Some((a, b, ..)) = c.range(v) {
            ranges.push((a, b));
        } else if let (Some(x), true) = (v.as_number(), is_complex) {
            let r = value::exact(x).unwrap_or(Expr::Real(x));
            ranges.push((negate(plus([r.clone(), times([r.clone(), Expr::sym("I")])?])?), plus([r.clone(), times([r, Expr::sym("I")])?])?));
        } else if let (Some(ends), false) = (v.as_array().map(|a| value::array_values(c.heap(), a)).filter(|e| e.len() == 2), c.is_record(v)) {
            ranges.push((c.expr(ends[0])?, c.expr(ends[1])?));
        } else {
            break;
        }
        i += 1;
    }
    if is_complex && ranges.len() == 2 {
        // The real parts, then the imaginary ones.
        let (y, x) = (ranges.remove(1), ranges.remove(0));
        let corner = |x: Expr, y: Expr| plus([x, times([y, Expr::sym("I")])?]);
        ranges.push((corner(x.0, y.0)?, corner(x.1, y.1)?));
    }
    for (i, (a, b)) in ranges.into_iter().enumerate() {
        // A sound starts at 0.
        args.push(if head == "AudioGenerate" && a.is_zero() { Expr::list([held.variable(i)?, b]) } else { held.spec(i, a, b)? });
    }
    while i < c.args.len() {
        let v = c.args[i];
        if c.is_record(v) {
            args.extend(options(c, head, v)?);
        } else {
            let e = c.expr(v)?;
            args.push(e);
        }
        i += 1;
    }
    let e = draw(c, head, args)?;
    Ok(c.give(e))
}

/// `{range: 0..1, start: 0.5, step: 0.1, label: "shift"}`, or `choices` in the place of the range.
fn control(c: &mut Call, x: Expr, o: ScriptObject) -> Result<Expr> {
    let (mut range, mut step, mut start, mut label) = (Vec::new(), None, None, None);
    for (field, v) in value::fields(c.heap(), o) {
        match (&*field, c.range(v)) {
            ("range", Some((a, b, own, _))) => {
                range = vec![a, b];
                step = step.or(own);
            }
            ("choices", _) => range = vec![c.expr(v)?],
            ("step", _) => step = Some(c.expr(v)?),
            ("start", _) => start = Some(c.expr(v)?),
            ("label", _) => label = Some(c.expr(v)?),
            _ => return bad(format!("`{field}` is no part of a control: range, choices, start, step or label")),
        }
    }
    let Some(first) = range.first() else { return bad("a control has a range or choices") };
    let start = start.unwrap_or_else(|| if range.len() == 1 { first.items().and_then(|i| i.first().cloned()) } else { None }.unwrap_or(first.clone()));
    let named = Expr::list([x, start].into_iter().chain(label).collect::<Vec<_>>());
    Ok(Expr::list(std::iter::once(named).chain(range).chain(step).collect::<Vec<_>>()))
}

/// `manipulate(|a, b| picture, 0..2, [1, 2, 3])`: the picture as a formula of the controls.
pub(super) fn manipulate(c: &mut Call, head: &'static str) -> Answer {
    let holding = c.shared.holding.replace(true);
    let held = c.held(&c.probe(), false);
    c.shared.holding.set(holding);
    let held = held?;
    let mut args = vec![held.body.clone()];
    for i in held.next..c.args.len() {
        let v = c.args[i];
        let x = held.variable(i - held.next)?;
        if let (true, Some(o)) = (c.is_record(v), v.as_object()) {
            args.push(control(c, x, o)?);
            continue;
        }
        args.push(match c.range(v) {
            Some((a, b, step, _)) => Expr::list([x, a, b].into_iter().chain(step).collect::<Vec<_>>()),
            None => {
                let choices = c.expr(v)?;
                if !choices.is_list() {
                    return bad(format!("`{choices}` is no control: a range `a..b`, or a list of choices"));
                }
                Expr::list([x, choices])
            }
        });
    }
    let e = draw(c, head, args)?;
    Ok(c.give(e))
}

fn is_solid(e: &Expr) -> bool {
    if let Some(items) = e.items() {
        return items.iter().any(is_solid);
    }
    fn has_height(e: &Expr) -> bool {
        e.items().is_some_and(|i| if i.first().is_some_and(Expr::is_list) { has_height(&i[0]) } else { i.len() == 3 })
    }
    match e.as_call() {
        Some(("Sphere" | "Cuboid" | "Cylinder" | "Cone" | "Tube", _)) => true,
        Some(("Point" | "Line" | "Arrow" | "Polygon", [p, ..])) => has_height(p),
        Some(("Text", [_, at, ..])) => has_height(at),
        Some(("Style", [inner, ..])) => is_solid(inner),
        _ => false,
    }
}

/// `show([part, picture, ...], options)`: pictures on top of each other, with loose primitives as a picture of their own.
pub(super) fn show(c: &mut Call, head: &'static str) -> Answer {
    let mut parts = Vec::new();
    let mut rules = Vec::new();
    for i in 0..c.args.len() {
        let v = c.args[i];
        if i > 0 && c.is_record(v) {
            rules.extend(options(c, head, v)?);
            continue;
        }
        let e = c.expr(v)?;
        match e.items() {
            Some(items) => parts.extend(items.into_owned()),
            None => parts.push(e),
        }
    }
    let solid = parts.iter().any(is_solid) || parts.iter().any(|p| matches!(p, Expr::Graphic(g) if matches!(**g, crate::graphics::Graphic::D3(_))));
    let graphics = if solid { "Graphics3D" } else { "Graphics" };
    let (mut pictures, mut loose): (Vec<Expr>, Vec<Expr>) = (Vec::new(), Vec::new());
    for p in parts {
        if matches!(p, Expr::Graphic(_)) {
            // In the order they are drawn.
            if !loose.is_empty() {
                pictures.push(c.apply(graphics, vec![Expr::list(std::mem::take(&mut loose))])?);
            }
            pictures.push(p);
        } else {
            loose.push(p);
        }
    }
    if pictures.is_empty() {
        let e = c.apply(graphics, std::iter::once(Expr::list(loose)).chain(rules).collect())?;
        return Ok(c.give(e));
    }
    if !loose.is_empty() {
        pictures.push(c.apply(graphics, vec![Expr::list(loose)])?);
    }
    pictures.extend(rules);
    let e = c.apply(head, pictures)?;
    Ok(c.give(e))
}

/// A primitive, with a style around it where the last argument is an object.
pub(super) fn primitive(c: &mut Call, head: &'static str) -> Answer {
    let mut directives = Vec::new();
    let mut args = Vec::new();
    for i in 0..c.args.len() {
        let v = c.args[i];
        if i > 0 && i + 1 == c.args.len() && c.is_record(v) {
            let fields = v.as_object().map(|o| value::fields(c.heap(), o)).unwrap_or_default();
            for (field, v) in fields {
                match directive(c, &field, v)? {
                    Some(d) => directives.push(d),
                    None => return bad(format!("`{field}` is no style of a primitive: color, opacity, width, dash, size, fill, edge or font_size")),
                }
            }
            continue;
        }
        let e = c.expr(v)?;
        args.push(if e.is_sym("Null") { Expr::sym("None") } else { e });
    }
    let args = match (head, args.len()) {
        // `arrow(from, to)`, `line(from, to)`; `cylinder(a, b, r)`.
        ("Arrow" | "Line", 2) => vec![Expr::list(args)],
        ("Cylinder" | "Cone", 2 | 3) if args[1].is_list() => {
            let r = args.get(2).cloned();
            args.truncate(2);
            std::iter::once(Expr::list(args)).chain(r).collect()
        }
        _ => args,
    };
    // A path is worked out from its places.
    let e = if head == "GeoPath" { c.apply(head, args)? } else { Expr::call(head, args) };
    let e = if directives.is_empty() { e } else { Expr::call("Style", std::iter::once(e).chain(directives).collect::<Vec<_>>()) };
    Ok(c.give_term(e))
}

/// The heads whose calls are parts of pictures, with their Splash names.
pub(super) fn parts() -> impl Iterator<Item = (String, &'static str)> {
    PARTS.iter().map(|head| (names::of_head(head).into_owned(), *head)).chain([("points".to_string(), "Point"), ("bezier".to_string(), "BezierCurve")])
}
