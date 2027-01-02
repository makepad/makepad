//! Pictures of data: points and lines, charts, networks, trees, areas and tables.
//!
//! A network starts from its hop distances (the main axes of the distances to a few vertices far apart, which unfold a long or
//! flat graph at once) and settles under springs along its edges and a repulsion between all vertices.

use crate::syntax::names;
use super::expr::{self, wrong};
use super::plots::{area, data_plots, each, label_unit, magnitude, plot_frame, styled, unit_of, Fill, Options};
use super::{
    Aspect, AxisScale, Cell, Color, ColorMap, Directive, Frame2, Frame3, Graphic, Graphic2D, Graphic3D, GraphicGrid, Label, Node2, Node3, Point2, Round, Size,
};
use crate::error::{MathsError, Result};
use crate::expr::numeric::to_real;
use crate::expr::{Env, Expr, Registry};
use crate::num::UnitExpr;
use std::collections::{HashMap, VecDeque};

pub(super) fn register(r: &mut Registry) {
    use AxisScale::{Linear, Log};
    data_plots! { r,
        "ListPlot" => |env, e, rest| list_plot(env, "ListPlot", [Linear, Linear], e, rest), "list_plot([y1, y2, ...]), list_plot([[x1, y1], ...]), list_plot([data, data, ...]): points";
        "ListLinePlot" => |env, e, rest| list_plot(env, "ListLinePlot", [Linear, Linear], e, rest), "list_line_plot(data): a line through points";
        "ListLogPlot" => |env, e, rest| list_plot(env, "ListLogPlot", [Linear, Log], e, rest), "list_log_plot(data): points with a logarithmic height";
        "ListLogLinearPlot" => |env, e, rest| list_plot(env, "ListLogLinearPlot", [Log, Linear], e, rest), "list_log_linear_plot(data): points over a logarithmic x";
        "ListLogLogPlot" => |env, e, rest| list_plot(env, "ListLogLogPlot", [Log, Log], e, rest), "list_log_log_plot(data): points on two logarithmic axes";
        "BarChart" => bar_chart, "bar_chart([a, b, ...]), bar_chart([[a, b], [c, d], ...], {chart_layout: \"stacked\"}): bars, alone or in groups";
        "Histogram" => histogram, "histogram(data), histogram(data, bins): how many values lie in each range";
        "PieChart" => pie_chart, "pie_chart([a, b, ...]): the shares of a whole";
        "GraphPlot" => graph_plot, "graph_plot([[a, b], [c, d], ...]): a network laid out in the plane";
        "GraphPlot3D" => graph_plot_3d, "graph_plot_3d([[a, b], [c, d], ...]): a network laid out in space";
        "TreeForm" => tree_form, "tree_form(expr): an expression as a tree of heads and arguments";
        "TreemapChart" => treemap_chart, "treemap_chart([a, b, ...]), treemap_chart([rule(label, weight), ...]): weights as areas";
        "TableForm" => table_form, "table_form([[a, b], [c, d]], {table_headings: [rows, columns]}): values in rows and columns";
        "Dataset" => dataset, "dataset([{name: value, ...}, ...]): records as a table";
    }
}

/// Numbers with one unit for all that have one.
#[derive(Default)]
struct Measure {
    unit: Option<UnitExpr>,
}

impl Measure {
    /// NaN for what is no number or of another kind.
    fn read(&mut self, e: &Expr) -> f64 {
        let Expr::Quantity(q) = e else { return to_real(e).unwrap_or(f64::NAN) };
        if self.unit.is_none() {
            self.unit = unit_of(q).ok();
        }
        self.unit.as_ref().and_then(|u| magnitude(e, u)).unwrap_or(f64::NAN)
    }
}

fn is_pair(e: &Expr) -> bool {
    e.items().is_some_and(|i| i.len() == 2 && !i.iter().any(Expr::is_list))
}

/// The series in data: points `[x, y]`, or heights over 1, 2, ...; or a list of such. NaN stands for a missing value.
fn series(e: &Expr, x: &mut Measure, y: &mut Measure) -> Result<Vec<Vec<Point2>>> {
    let items = match e {
        Expr::Assoc(pairs) => pairs.iter().map(|p| p.1.clone()).collect(),
        _ => e.items().ok_or_else(|| MathsError::Argument(format!("`{e}` is no list of data")))?.into_owned(),
    };
    if items.is_empty() {
        return wrong("there is no data to plot");
    }
    let one = |items: &[Expr], x: &mut Measure, y: &mut Measure| -> Option<Vec<Point2>> {
        if items.iter().all(is_pair) {
            return Some(items.iter().map(|p| each(p)).map(|p| [x.read(&p[0]), y.read(&p[1])]).collect());
        }
        let flat = !items.iter().any(|i| i.is_list() || matches!(i, Expr::Assoc(_)));
        flat.then(|| items.iter().enumerate().map(|(i, v)| [(i + 1) as f64, y.read(v)]).collect())
    };
    if let Some(points) = one(&items, x, y) {
        return Ok(vec![points]);
    }
    items.iter().map(|s| {
        let inner = if let Expr::Assoc(pairs) = s { pairs.iter().map(|p| p.1.clone()).collect() } else { each(s) };
        one(&inner, x, y).ok_or_else(|| MathsError::Argument(format!("`{s}` is no series: numbers, or points [x, y]")))
    }).collect()
}

fn hull(values: impl Iterator<Item = f64>) -> Option<[f64; 2]> {
    let [a, b] = values.filter(|v| v.is_finite()).fold([f64::INFINITY, f64::NEG_INFINITY], |[a, b], v| [a.min(v), b.max(v)]);
    (a <= b).then_some([a, b])
}

/// The legend an option names: nothing for `None`.
fn legend(options: &mut Options, names: &[&str]) -> Vec<Expr> {
    names.iter().find_map(|n| options.take(n)).filter(|e| !e.is_sym("None")).map_or_else(Vec::new, |e| each(&e))
}

/// Outlines of markers around (0, 0), about 1 in radius.
fn marker(i: usize) -> Vec<Point2> {
    let ring = |n: usize, start: f64, radius: &dyn Fn(usize) -> f64| -> Vec<Point2> {
        (0..n).map(|k| {
            let (sin, cos) = (start + std::f64::consts::TAU * k as f64 / n as f64).sin_cos();
            [radius(k) * cos, radius(k) * sin]
        }).collect()
    };
    let quarter = std::f64::consts::FRAC_PI_2;
    match i % 6 {
        0 => ring(20, 0.0, &|_| 1.0),
        1 => ring(4, quarter / 2.0, &|_| 1.25),
        2 => ring(4, 0.0, &|_| 1.35),
        3 => ring(3, quarter, &|_| 1.4),
        4 => ring(3, -quarter, &|_| 1.4),
        _ => ring(10, quarter, &|k| if k % 2 == 0 { 1.6 } else { 0.7 }),
    }
}

fn list_plot(env: &mut Env, name: &'static str, scales: [AxisScale; 2], e: &Expr, rest: &[Expr]) -> Result<Graphic> {
    let mut options = Options::new(name, rest)?;
    let (mut x, mut y) = (Measure::default(), Measure::default());
    let mut data = series(e, &mut x, &mut y)?;
    env.charge(data.iter().map(|d| d.len() as u64).sum())?;
    let joined = options.flag("Joined", name == "ListLinePlot")?;
    let styles = options.styles("PlotStyle")?;
    let filling = Fill::read(options.take("Filling"), data.len())?;
    let has_markers = options.given("PlotMarkers");
    let markers = options.take("PlotMarkers");
    let has_markers = has_markers && markers.as_ref().is_none_or(|m| !m.is_sym("None"));
    let mut frame = plot_frame();
    [frame.x.scale, frame.y.scale] = scales;
    frame.legend = legend(&mut options, &["PlotLegends"]);
    if let Some(e) = options.take("DataRange") {
        let [lo, hi] = expr::point::<2>(&e)?;
        for points in &mut data {
            let last = (points.len().max(2) - 1) as f64;
            points.iter_mut().enumerate().for_each(|(i, p)| p[0] = lo + (hi - lo) * i as f64 / last);
        }
    }
    options.frame2(&mut frame)?;
    label_unit(&mut frame.x, x.unit.as_ref());
    label_unit(&mut frame.y, y.unit.as_ref());
    let scales = [frame.x.scale, frame.y.scale];
    // What has no place on a logarithmic axis is missing.
    let placed = |p: &Point2| scales[0].place(p[0]).is_finite() && scales[1].place(p[1]).is_finite();
    let shown = |k: usize| hull(data.iter().flatten().filter(|p| placed(p)).map(|p| p[k]));
    let (Some(xs), Some(mut ys)) = (shown(0), shown(1)) else { return wrong(format!("`{e}` has no numbers to show on these axes")) };
    if filling.contains(&Some(Fill::Axis)) && scales[1] == AxisScale::Linear {
        ys = [ys[0].min(0.0), ys[1].max(0.0)];
    }
    let xs = *frame.x.range.get_or_insert(super::padded(xs, scales[0]));
    let ys = *frame.y.range.get_or_insert(super::padded(ys, scales[1]));

    let lines: Vec<Vec<Vec<Point2>>> = data.iter().map(|points| points.split(|p| !placed(p)).filter(|l| !l.is_empty()).map(<[Point2]>::to_vec).collect()).collect();
    let mut nodes = Vec::new();
    for (i, fill) in filling.iter().enumerate() {
        let Some(fill) = fill else { continue };
        let level = |x: f64| fill.level(x, ys, scales[1], &lines);
        let mut style = styled(i, &[], &styles);
        style.push(Directive::Opacity(if joined { 0.2 } else { 0.45 }));
        let parts: Vec<Node2> = if joined {
            lines[i].iter().flat_map(|l| area(l, &level)).map(Node2::Polygon).collect()
        } else {
            // Without a line, a stem for each point.
            lines[i].iter().flatten().filter_map(|p| level(p[0]).map(|b| Node2::Line(vec![[p[0], b], *p]))).collect()
        };
        nodes.push(Node2::Group(style.into_iter().map(Node2::Style).chain(parts).collect()));
    }
    for (i, pieces) in lines.into_iter().enumerate() {
        let usual = [Directive::Thickness(Size::Points(2.0)), Directive::PointSize(Size::Points(5.5))];
        let mut group: Vec<Node2> = styled(i, &usual, &styles).into_iter().map(Node2::Style).collect();
        let points: Vec<Point2> = pieces.concat();
        // A lone point between two gaps is no line.
        let lone: Vec<Point2> = pieces.iter().filter(|p| p.len() == 1).flatten().copied().collect();
        if joined {
            group.extend(pieces.into_iter().filter(|p| p.len() > 1).map(Node2::Line));
        }
        if has_markers {
            let text = markers.as_ref().map(each).filter(|m| !m.is_empty()).map(|m| m[i % m.len()].clone());
            if let Some(content) = text {
                group.extend(points.into_iter().map(|at| Node2::Text(Label { content: content.clone(), at, anchor: [0.0; 2] })));
            } else {
                // Equally wide and high on the screen, whatever the axes show.
                let span = |k: usize, r: [f64; 2]| scales[k].place(r[1]) - scales[k].place(r[0]);
                let ratio = if let Aspect::Ratio(r) = frame.aspect { r } else { span(1, ys) / span(0, xs) };
                let size = [0.009 * span(0, xs), 0.009 * span(1, ys) / ratio];
                let outline = marker(i);
                let around = |p: Point2| outline.iter().map(|m| std::array::from_fn(|k| scales[k].value(scales[k].place(p[k]) + m[k] * size[k]))).collect();
                group.extend(points.into_iter().map(|p| Node2::Polygon(around(p))));
            }
        } else if !joined {
            group.push(Node2::Points(points));
        } else if !lone.is_empty() {
            group.push(Node2::Points(lone));
        }
        nodes.push(Node2::Group(group));
    }
    Ok(Graphic::D2(Graphic2D { nodes, frame }))
}

/// Values with their labels: `rule(label, value)`, an association, or bare values.
fn labelled(e: &Expr) -> Vec<(Option<Expr>, Expr)> {
    if let Expr::Assoc(pairs) = e {
        return pairs.iter().map(|(k, v)| (Some(k.clone()), v.clone())).collect();
    }
    each(e).into_iter().map(|i| match i.args_of("Rule") {
        Some([label, value]) => (Some(label.clone()), value.clone()),
        _ => (None, i),
    }).collect()
}

/// The colours of `n` parts of a chart: `ChartStyle`, or those of series.
fn chart_colors(env: &mut Env, options: &mut Options, n: usize) -> Result<Option<Vec<Color>>> {
    let map = match options.take("ChartStyle") {
        Some(e) => match (Color::from_expr(&e), ColorMap::from_expr(&e)) {
            (Some(one), _) => return Ok(Some(vec![one; n])),
            (_, Some(ColorMap::Custom(all))) => return Ok(Some((0..n).map(|i| all[i % all.len()]).collect())),
            (_, Some(map)) => map,
            _ => return wrong(format!("`{e}` is no colour, list of colours or colour map")),
        },
        None if options.given("ColorFunction") => options.color_map(env, ColorMap::Viridis)?,
        None => return Ok(None),
    };
    // Between the ends of the map, which are close to black or white in some.
    Ok(Some((0..n).map(|i| map.at(0.08 + 0.84 * if n > 1 { i as f64 / (n - 1) as f64 } else { 0.5 })).collect()))
}

fn bar_chart(env: &mut Env, e: &Expr, rest: &[Expr]) -> Result<Graphic> {
    let mut options = Options::new("BarChart", rest)?;
    let data = labelled(e);
    if data.is_empty() {
        return wrong("there is no data to chart");
    }
    let mut measure = Measure::default();
    let grouped = data.iter().any(|d| d.1.is_list() || matches!(d.1, Expr::Assoc(_)));
    let groups: Vec<Vec<f64>> = data.iter().map(|d| labelled(&d.1).iter().map(|v| measure.read(&v.1)).collect()).collect();
    let stacked = match options.take("ChartLayout") {
        Some(Expr::Str(s)) if &*s == "Stacked" => true,
        Some(Expr::Str(s)) if &*s == "Grouped" => false,
        Some(e) => return wrong(format!("`{e}` is no chart layout: \"Grouped\" or \"Stacked\"")),
        None => false,
    };
    let widest = groups.iter().map(Vec::len).max().unwrap_or(1);
    let colors = chart_colors(env, &mut options, if grouped { widest } else { data.len() })?;
    let labels: Vec<Option<Expr>> = match options.take("ChartLabels").filter(|e| !e.is_sym("None")) {
        Some(e) => each(&e).into_iter().map(Some).collect(),
        None => data.iter().map(|d| d.0.clone()).collect(),
    };
    let mut frame = plot_frame();
    frame.legend = legend(&mut options, &["ChartLegends", "PlotLegends"]);
    options.frame2(&mut frame)?;
    label_unit(&mut frame.y, measure.unit.as_ref());

    let mut nodes = Vec::new();
    let mut current = None;
    for (g, values) in groups.iter().enumerate() {
        let left = g as f64 + 0.5 + 0.1;
        let width = 0.8 / if stacked { 1.0 } else { values.len().max(1) as f64 };
        let (mut up, mut down) = (0.0, 0.0);
        for (i, v) in values.iter().enumerate().filter(|v| v.1.is_finite()) {
            let color = match &colors {
                Some(all) => all[if grouped { i } else { g }],
                None => Color::of_series(if grouped { i } else { 0 }),
            };
            if current != Some(color) {
                nodes.push(Node2::Style(Directive::Color(color)));
                current = Some(color);
            }
            let from = if !stacked { 0.0 } else if *v < 0.0 { down } else { up };
            let to = from + v;
            if stacked {
                if *v < 0.0 { down = to } else { up = to }
            }
            let x = left + if stacked { 0.0 } else { width * i as f64 };
            nodes.push(Node2::Rectangle { min: [x, from.min(to)], max: [x + width, from.max(to)] });
        }
    }
    if nodes.is_empty() {
        return wrong(format!("`{e}` has no numbers to chart"));
    }
    let picture = Graphic2D { nodes, frame };
    let heights = picture.bounds().range(1);
    let mut frame = picture.frame;
    frame.x.range.get_or_insert([0.5, groups.len() as f64 + 0.5]);
    if frame.y.range.is_none() {
        // Bars stand on the axis itself.
        frame.y.range = heights.map(|[lo, hi]| {
            let room = 0.05 * (hi - lo).max(f64::MIN_POSITIVE);
            [if lo < 0.0 { lo - room } else { 0.0 }, if hi > 0.0 { hi + room } else { 0.0 }]
        }).filter(|r| r[0] < r[1]);
    }
    if frame.x.ticks.is_none() {
        frame.x.ticks = Some(labels.into_iter().enumerate().filter_map(|(i, l)| Some(((i + 1) as f64, l?))).collect());
    }
    Ok(Graphic::D2(Graphic2D { nodes: picture.nodes, frame }))
}

/// The limits of a histogram's bins: `n` of them, those of a width `[w]` or `[from, to, w]`, given limits `[[a, b, ...]]`, or
/// by a rule's name.
fn bins(spec: Option<&Expr>, sorted: &[f64]) -> Result<Vec<f64>> {
    let (lo, hi) = (sorted[0], sorted[sorted.len() - 1]);
    let n = sorted.len() as f64;
    let steps = |from: f64, to: f64, width: f64| -> Result<Vec<f64>> {
        let count = ((to - from) / width - 1e-9).ceil().max(1.0);
        if !(width > 0.0) || !(count < 1e6) {
            return wrong(format!("bins of width {width} do not divide the data"));
        }
        Ok((0..=count as usize).map(|i| from + width * i as f64).collect())
    };
    // From a multiple of the width, so that the limits are round.
    let aligned = |width: f64| {
        let from = (lo / width + 1e-9).floor() * width;
        // The largest value belongs inside the last bin.
        steps(from, if (hi / width).fract() == 0.0 { hi + 0.5 * width } else { hi }, width)
    };
    let mean = sorted.iter().sum::<f64>() / n;
    let deviation = (sorted.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (n - 1.0).max(1.0)).sqrt();
    let quantile = |q: f64| {
        let at = q * (n - 1.0);
        let i = at as usize;
        let next = sorted[(i + 1).min(sorted.len() - 1)];
        sorted[i] + (next - sorted[i]) * at.fract()
    };
    let scott = 3.49 * deviation / n.cbrt();
    let freedman = 2.0 * (quantile(0.75) - quantile(0.25)) / n.cbrt();
    let sturges = (hi - lo) / (n.log2() + 1.0);
    let round = |width: f64| {
        if !(width > 0.0) {
            return Ok(vec![lo - 0.5, lo + 0.5]);
        }
        let power = 10f64.powf(width.log10().floor());
        let nice = [1.0, 2.0, 5.0, 10.0].into_iter().min_by(|a, b| (a * power / width).ln().abs().total_cmp(&(b * power / width).ln().abs()));
        aligned(nice.unwrap_or(1.0) * power)
    };
    let Some(e) = spec.filter(|e| !e.is_sym("Automatic")) else {
        return round(if freedman > 0.0 { freedman } else if scott > 0.0 { scott } else { sturges });
    };
    if let Expr::Str(name) = e {
        return match &**name {
            "FreedmanDiaconis" => round(freedman),
            "Scott" => round(scott),
            "Sturges" => round(sturges),
            _ => wrong(format!("`{e}` is no way to choose bins: \"FreedmanDiaconis\", \"Scott\" or \"Sturges\"")),
        };
    }
    if let Some(n) = e.as_i64() {
        if !(1..=1_000_000).contains(&n) {
            return wrong(format!("a histogram has at least one bin, not {n}"));
        }
        if hi == lo {
            return Ok(vec![lo - 0.5, lo + 0.5]);
        }
        return Ok((0..=n).map(|i| if i == n { hi } else { lo + (hi - lo) * i as f64 / n as f64 }).collect());
    }
    match e.items().as_deref() {
        Some([w]) if !w.is_list() => aligned(expr::number(w)?),
        Some([limits]) => {
            let limits = each(limits).iter().map(expr::number).collect::<Result<Vec<_>>>()?;
            if limits.len() < 2 || limits.windows(2).any(|w| w[0] >= w[1]) {
                return wrong(format!("`{e}` are no ascending limits"));
            }
            Ok(limits)
        }
        Some([from, to, w]) => steps(expr::number(from)?, expr::number(to)?, expr::number(w)?),
        _ => wrong(format!("`{e}` are no bins: a number of them, [width], [from, to, width] or [[limits]]")),
    }
}

fn histogram(env: &mut Env, e: &Expr, rest: &[Expr]) -> Result<Graphic> {
    let given = rest.iter().take_while(|a| !matches!(a.as_call(), Some(("Rule", _)))).count();
    let (positional, rest) = rest.split_at(given);
    let mut options = Options::new("Histogram", rest)?;
    let mut measure = Measure::default();
    let sets: Vec<Vec<f64>> = match e.items() {
        Some(items) if items.iter().any(Expr::is_list) => items.iter().map(|s| each(s).iter().map(|v| measure.read(v)).collect()).collect(),
        Some(items) => vec![items.iter().map(|v| measure.read(v)).collect()],
        None => return wrong(format!("`{e}` is no list of data")),
    };
    let mut all: Vec<f64> = sets.iter().flatten().copied().filter(|v| v.is_finite()).collect();
    if all.is_empty() {
        return wrong("there is no data to count");
    }
    env.charge(4 * all.len() as u64)?;
    all.sort_by(f64::total_cmp);
    let limits = bins(positional.first(), &all)?;
    let height = match positional.get(1) {
        None => "Count",
        Some(Expr::Str(s)) if matches!(&**s, "Count" | "Probability" | "PDF") => s,
        Some(e) => return wrong(format!("`{e}` is no height: \"count\", \"probability\" or \"pdf\"")),
    };
    let colors = chart_colors(env, &mut options, sets.len())?;
    let mut frame = plot_frame();
    frame.legend = legend(&mut options, &["ChartLegends", "PlotLegends"]);
    options.frame2(&mut frame)?;
    label_unit(&mut frame.x, measure.unit.as_ref());
    let last = limits.len() - 1;
    let mut nodes = Vec::new();
    let mut highest = 0.0f64;
    for (i, set) in sets.iter().enumerate() {
        let mut counts = vec![0usize; last];
        let mut total = 0;
        for v in set.iter().filter(|v| v.is_finite()) {
            total += 1;
            // Each bin has its lower limit, the last one both.
            let at = limits.partition_point(|l| l <= v);
            if at > 0 && (at <= last || *v == limits[last]) {
                counts[at.min(last) - 1] += 1;
            }
        }
        let color = colors.as_ref().map_or_else(|| Color::of_series(i), |c| c[i]);
        let mut group = vec![Node2::Style(Directive::Color(color))];
        if sets.len() > 1 {
            group.push(Node2::Style(Directive::Opacity(0.55)));
        }
        group.push(Node2::Style(Directive::Edge(Some(Color::rgb(1.0, 1.0, 1.0)))));
        group.push(Node2::Style(Directive::Thickness(Size::Points(0.75))));
        for (k, count) in counts.iter().enumerate().filter(|c| *c.1 > 0) {
            let share = *count as f64 / f64::from(total.max(1));
            let h = match height {
                "Count" => *count as f64,
                "Probability" => share,
                _ => share / (limits[k + 1] - limits[k]),
            };
            highest = highest.max(h);
            group.push(Node2::Rectangle { min: [limits[k], 0.0], max: [limits[k + 1], h] });
        }
        nodes.push(Node2::Group(group));
    }
    frame.x.range = frame.x.range.or(Some(super::padded([limits[0], limits[last]], AxisScale::Linear)));
    frame.y.range = frame.y.range.or((highest > 0.0).then_some([0.0, 1.05 * highest]));
    Ok(Graphic::D2(Graphic2D { nodes, frame }))
}

fn pie_chart(env: &mut Env, e: &Expr, rest: &[Expr]) -> Result<Graphic> {
    let mut options = Options::new("PieChart", rest)?;
    let data = labelled(e);
    let mut measure = Measure::default();
    let values: Vec<f64> = data.iter().map(|d| measure.read(&d.1)).collect();
    let total: f64 = values.iter().sum();
    if !(total > 0.0) || !total.is_finite() || values.iter().any(|v| *v < 0.0) {
        return wrong(format!("pie_chart takes the parts of a whole, numbers from 0, not `{e}`"));
    }
    let colors = chart_colors(env, &mut options, values.len())?;
    let given = options.take("ChartLabels").filter(|e| !e.is_sym("None")).map(|e| each(&e));
    let mut frame = Frame2 { legend: legend(&mut options, &["ChartLegends", "PlotLegends"]), ..Default::default() };
    options.frame2(&mut frame)?;
    let white = Color::rgb(1.0, 1.0, 1.0);
    let mut nodes = vec![Node2::Style(Directive::Edge(Some(white))), Node2::Style(Directive::Thickness(Size::Points(1.5)))];
    let mut texts = vec![Node2::Style(Directive::FontSize(13.0))];
    let mut done = 0.0;
    for (i, value) in values.iter().enumerate().filter(|v| *v.1 > 0.0) {
        // Clockwise from the top.
        let at = |share: f64| std::f64::consts::FRAC_PI_2 - std::f64::consts::TAU * share / total;
        let (from, to) = (at(done + value), at(done));
        done += value;
        nodes.push(Node2::Style(Directive::Color(colors.as_ref().map_or_else(|| Color::of_series(i), |c| c[i]))));
        let arc = (*value < total).then_some([from, to]);
        nodes.push(Node2::Disk(Round { center: [0.0; 2], radii: [1.0; 2], arc }));
        let label = given.as_ref().map_or_else(|| data[i].0.clone(), |g| g.get(i).cloned());
        if let Some(content) = label {
            // Inside a wide sector, beside a narrow one.
            let wide = value / total > 0.07;
            let (sin, cos) = (0.5 * (from + to)).sin_cos();
            let far = if !wide { 1.08 } else if *value < total { 0.62 } else { 0.0 };
            texts.push(Node2::Style(if wide { Directive::Color(white) } else { Directive::Color(Color::from_hex(0x808080)) }));
            texts.push(Node2::Text(Label { content, at: [far * cos, far * sin], anchor: if wide { [0.0; 2] } else { [-cos.signum(), 0.0] } }));
        }
    }
    if texts.len() > 1 {
        nodes.push(Node2::Group(texts));
    }
    Ok(Graphic::D2(Graphic2D { nodes, frame }))
}

/// Vertices by name, and edges between their numbers.
#[derive(Default)]
struct Network {
    names: Vec<Expr>,
    known: HashMap<Expr, usize>,
    /// From, to, and whether that way matters.
    edges: Vec<(usize, usize, bool)>,
}

impl Network {
    fn vertex(&mut self, name: &Expr) -> usize {
        *self.known.entry(name.clone()).or_insert_with(|| {
            self.names.push(name.clone());
            self.names.len() - 1
        })
    }

    fn edge(&mut self, e: &Expr) -> Result<()> {
        match e.as_call() {
            Some(("Rule" | "DirectedEdge", [a, b, ..])) => {
                let ends = (self.vertex(a), self.vertex(b));
                self.edges.push((ends.0, ends.1, true));
            }
            Some(("UndirectedEdge" | "TwoWayRule", [a, b, ..])) => {
                let ends = (self.vertex(a), self.vertex(b));
                self.edges.push((ends.0, ends.1, false));
            }
            _ => {
                // An edge of a hypergraph is a path through its vertices.
                let items = e.items().filter(|i| !i.is_empty() && !i.iter().any(Expr::is_list));
                let Some(items) = items else { return wrong(format!("`{e}` is no edge: [a, b] or undirected_edge(a, b)")) };
                let path: Vec<usize> = items.iter().map(|v| self.vertex(v)).collect();
                self.edges.extend(path.windows(2).map(|w| (w[0], w[1], false)));
            }
        }
        Ok(())
    }

    /// From edges, `graph(edges)`, `graph(vertices, edges)`, or a square matrix with a number for each edge.
    fn read(e: &Expr) -> Result<Network> {
        let mut g = Network::default();
        if let Some(args) = e.args_of("Graph") {
            let is_edge = |e: &Expr| e.is_list() || matches!(e.as_call(), Some(("Rule" | "DirectedEdge" | "UndirectedEdge" | "TwoWayRule", _)));
            let lists: Vec<&Expr> = args.iter().filter(|a| a.is_list()).collect();
            let edges = match lists[..] {
                [edges] => edges,
                [vertices, edges, ..] if !each(vertices).iter().any(is_edge) => {
                    each(vertices).iter().for_each(|v| {
                        g.vertex(v);
                    });
                    edges
                }
                [edges, ..] => edges,
                [] => return wrong(format!("`{e}` has no edges")),
            };
            each(edges).iter().try_for_each(|e| g.edge(e))?;
        } else {
            let items = e.items().ok_or_else(|| MathsError::Argument(format!("`{e}` is no graph: write a list of edges [a, b]")))?;
            let n = items.len();
            let square = n >= 3 && items.iter().all(|r| r.items().is_some_and(|r| r.len() == n));
            let rows: Option<Vec<Vec<f64>>> = if square { items.iter().map(Expr::to_f64s).collect() } else { None };
            // Vertices are rarely called 0; a matrix without a 0 joins all.
            match rows.filter(|r| r.iter().flatten().any(|x| *x == 0.0)) {
                Some(rows) => {
                    (1..=n).for_each(|i| {
                        g.vertex(&Expr::int(i as i64));
                    });
                    for i in 0..n {
                        for j in 0..n {
                            let mutual = rows[i][j] == rows[j][i];
                            if rows[i][j] != 0.0 && (!mutual || i <= j) {
                                g.edges.push((i, j, !mutual));
                            }
                        }
                    }
                }
                None => items.iter().try_for_each(|e| g.edge(e))?,
            }
        }
        if g.names.is_empty() {
            return wrong("the graph is empty");
        }
        Ok(g)
    }

    fn neighbours(&self) -> Vec<Vec<usize>> {
        let mut out = vec![Vec::new(); self.names.len()];
        for (a, b, _) in self.edges.iter().filter(|e| e.0 != e.1) {
            out[*a].push(*b);
            out[*b].push(*a);
        }
        out
    }
}

/// Numbers from 0 to 1 without a pattern, the same each time.
fn scattered(i: usize) -> f64 {
    let mut x = (i as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x = (x ^ x >> 30).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ x >> 27).wrapping_mul(0x94D0_49BB_1331_11EB);
    ((x ^ x >> 31) >> 11) as f64 / (1u64 << 53) as f64
}

/// The `D` strongest directions of a symmetric matrix with no negative ones, by repeated application.
fn strongest<const D: usize>(n: usize, turns: usize, apply: &dyn Fn(&[f64]) -> Vec<f64>) -> [Vec<f64>; D] {
    let mut axes: [Vec<f64>; D] = std::array::from_fn(|k| (0..n).map(|i| scattered(k * n + i) - 0.5).collect());
    for _ in 0..turns {
        for k in 0..D {
            let mut x = apply(&axes[k]);
            for before in &axes[..k] {
                let share: f64 = x.iter().zip(before).map(|(a, b)| a * b).sum();
                x.iter_mut().zip(before).for_each(|(a, b)| *a -= share * b);
            }
            let size = x.iter().map(|a| a * a).sum::<f64>().sqrt();
            x.iter_mut().for_each(|a| *a = if size > 1e-12 { *a / size } else { 0.0 });
            axes[k] = x;
        }
    }
    axes
}

/// Where the vertices of a connected graph lie by their hop distances: the main axes of the distances to up to 50 vertices far from each other.
fn unfolded<const D: usize>(near: &[Vec<usize>]) -> Vec<[f64; D]> {
    let n = near.len();
    let count = n.min(50);
    let mut closest = vec![usize::MAX; n];
    let mut columns: Vec<Vec<f64>> = Vec::with_capacity(count);
    let mut pivot = 0;
    for _ in 0..count {
        let mut hops = vec![usize::MAX; n];
        hops[pivot] = 0;
        let mut queue = VecDeque::from([pivot]);
        while let Some(v) = queue.pop_front() {
            for w in &near[v] {
                if hops[*w] == usize::MAX {
                    hops[*w] = hops[v] + 1;
                    queue.push_back(*w);
                }
            }
        }
        columns.push(hops.iter().map(|h| (*h * *h) as f64).collect());
        closest.iter_mut().zip(&hops).for_each(|(c, h)| *c = (*c).min(*h));
        pivot = (0..n).max_by_key(|i| (closest[*i], n - i)).unwrap_or(0);
    }
    // Squared distances without the means of rows and columns are products of positions.
    let column_means: Vec<f64> = columns.iter().map(|c| c.iter().sum::<f64>() / n as f64).collect();
    let mean = column_means.iter().sum::<f64>() / count as f64;
    let rows: Vec<Vec<f64>> = (0..n).map(|i| {
        let own = columns.iter().map(|c| c[i]).sum::<f64>() / count as f64;
        columns.iter().zip(&column_means).map(|(c, m)| -0.5 * (c[i] - own - m + mean)).collect()
    }).collect();
    let apply = |x: &[f64]| {
        let mut out = vec![0.0; count];
        for row in &rows {
            let y: f64 = row.iter().zip(x).map(|(a, b)| a * b).sum();
            out.iter_mut().zip(row).for_each(|(o, a)| *o += a * y);
        }
        out
    };
    let axes = strongest::<D>(count, 60, &apply);
    let places: Vec<[f64; D]> = rows.iter().map(|r| std::array::from_fn(|k| r.iter().zip(&axes[k]).map(|(a, b)| a * b).sum())).collect();
    // So that the farthest pair is about as far apart as its hops.
    let span = (0..D).filter_map(|k| hull(places.iter().map(|p| p[k]))).map(|[a, b]| b - a).fold(0.0, f64::max);
    let hops = columns.iter().flatten().fold(1.0, |a: f64, b| a.max(*b)).sqrt();
    let scale = if span > 0.0 { hops / span } else { 1.0 };
    places.into_iter().map(|p| p.map(|x| x * scale)).collect()
}

/// The push on each vertex from all others, `1 / distance`; far groups count as one.
fn repulsion<const D: usize>(p: &[[f64; D]]) -> Vec<[f64; D]> {
    let push = |a: &[f64; D], b: &[f64; D], weight: f64, out: &mut [f64; D]| {
        let d: [f64; D] = std::array::from_fn(|k| a[k] - b[k]);
        let square = d.iter().map(|x| x * x).sum::<f64>().max(1e-6);
        (0..D).for_each(|k| out[k] += weight * d[k] / square);
    };
    let n = p.len();
    let mut out = vec![[0.0; D]; n];
    if n <= 600 {
        // Two vertices push each other alike.
        for (i, a) in p.iter().enumerate() {
            let (before, here) = out.split_at_mut(i);
            for (b, theirs) in p.iter().zip(before) {
                let mut force = [0.0; D];
                push(a, b, 1.0, &mut force);
                (0..D).for_each(|k| {
                    here[0][k] += force[k];
                    theirs[k] -= force[k];
                });
            }
        }
        return out;
    }
    let mut bounds = super::Bounds::<D>::EMPTY;
    p.iter().for_each(|p| bounds.add(*p));
    let side = ((3f64.powi(D as i32) * n as f64).sqrt().powf(1.0 / D as f64).ceil() as usize).max(3);
    let cell = |p: &[f64; D]| -> [usize; D] {
        std::array::from_fn(|k| (((p[k] - bounds.min[k]) / (bounds.max[k] - bounds.min[k]).max(1e-9) * side as f64) as usize).min(side - 1))
    };
    let index = |c: &[usize; D]| c.iter().fold(0, |i, c| i * side + c);
    let mut cells: Vec<(Vec<usize>, [f64; D], [usize; D])> = vec![(Vec::new(), [0.0; D], [0; D]); side.pow(D as u32)];
    for (i, q) in p.iter().enumerate() {
        let at = cell(q);
        let (members, middle, place) = &mut cells[index(&at)];
        members.push(i);
        *place = at;
        (0..D).for_each(|k| middle[k] += q[k]);
    }
    cells.retain(|c| !c.0.is_empty());
    for (members, middle, _) in &mut cells {
        middle.iter_mut().for_each(|x| *x /= members.len() as f64);
    }
    for (members, _, here) in &cells {
        for (others, middle, there) in &cells {
            let beside = here.iter().zip(there).all(|(a, b)| a.abs_diff(*b) <= 1);
            for i in members {
                if beside {
                    others.iter().filter(|j| *j != i).for_each(|j| push(&p[*i], &p[*j], 1.0, &mut out[*i]));
                } else {
                    push(&p[*i], middle, others.len() as f64, &mut out[*i]);
                }
            }
        }
    }
    out
}

/// Places for the vertices, with edges about 1 long.
fn layout<const D: usize>(env: &mut Env, g: &Network, kind: Option<Expr>) -> Result<Vec<[f64; D]>> {
    let n = g.names.len();
    let near = g.neighbours();
    let kind = match &kind {
        None => "SpringElectricalEmbedding",
        Some(Expr::Str(s)) => s,
        Some(e) => return wrong(format!("`{e}` is no graph layout")),
    };
    match kind {
        "SpringElectricalEmbedding" | "SpringEmbedding" => {}
        "CircularEmbedding" => {
            // In space, evenly over a sphere.
            let golden = std::f64::consts::PI * (3.0 - 5f64.sqrt());
            let radius = if D == 2 { n as f64 / std::f64::consts::TAU } else { (n as f64).sqrt() / 2.0 }.max(0.5);
            return Ok((0..n).map(|i| {
                let share = i as f64 / n as f64;
                let (angle, z) = if D == 2 { (std::f64::consts::FRAC_PI_2 - std::f64::consts::TAU * share, 0.0) } else { (golden * i as f64, 1.0 - (2 * i + 1) as f64 / n as f64) };
                let ring = (1.0 - z * z).sqrt();
                let all = [ring * angle.cos(), ring * angle.sin(), z];
                std::array::from_fn(|k| radius * all[k])
            }).collect());
        }
        "SpectralEmbedding" => {
            // The slowest vibrations of the graph as a net of springs.
            let most = 2.0 * near.iter().map(Vec::len).max().unwrap_or(0).max(1) as f64;
            let turns = 600;
            env.charge((turns * D * (n + 2 * g.edges.len())) as u64)?;
            let apply = |x: &[f64]| {
                let mean = x.iter().sum::<f64>() / n as f64;
                (0..n).map(|i| near[i].iter().map(|j| x[*j] - x[i]).sum::<f64>() + most * (x[i] - mean)).collect::<Vec<f64>>()
            };
            let axes = strongest::<D>(n, turns, &apply);
            let places: Vec<[f64; D]> = (0..n).map(|i| std::array::from_fn(|k| axes[k][i])).collect();
            let span = mean_edge(g, &places);
            return Ok(places.into_iter().map(|p| p.map(|x| x / span)).collect());
        }
        _ => return wrong(format!("`{kind}` is no graph layout: \"SpringElectricalEmbedding\", \"CircularEmbedding\" or \"SpectralEmbedding\"")),
    }
    // Each connected part by itself: springs hold nothing else together.
    let mut own = vec![(usize::MAX, 0); n];
    let mut parts: Vec<Vec<usize>> = Vec::new();
    for v in 0..n {
        if own[v].0 != usize::MAX {
            continue;
        }
        own[v] = (parts.len(), 0);
        let mut part = vec![v];
        let mut next = 0;
        while next < part.len() {
            for w in &near[part[next]] {
                if own[*w].0 == usize::MAX {
                    own[*w] = (parts.len(), part.len());
                    part.push(*w);
                }
            }
            next += 1;
        }
        parts.push(part);
    }
    let mut edges = vec![Vec::new(); parts.len()];
    for (a, b, _) in &g.edges {
        edges[own[*a].0].push([own[*a].1, own[*b].1]);
    }
    let mut laid = Vec::with_capacity(parts.len());
    for (part, edges) in parts.iter().zip(&edges) {
        let near: Vec<Vec<usize>> = part.iter().map(|v| near[*v].iter().map(|w| own[*w].1).collect()).collect();
        laid.push(sprung::<D>(env, &near, edges)?);
    }
    beside(&mut laid);
    Ok((0..n).map(|v| laid[own[v].0][own[v].1]).collect())
}

/// Moves pictures into rows, the high ones first, that together are about as wide as they are high.
fn beside<const D: usize>(parts: &mut [Vec<[f64; D]>]) {
    const GAP: f64 = 1.0;
    let boxes: Vec<super::Bounds<D>> = parts.iter().map(|p| {
        let mut b = super::Bounds::EMPTY;
        p.iter().for_each(|p| b.add(*p));
        b
    }).collect();
    let size = |i: usize, k: usize| boxes[i].max[k] - boxes[i].min[k] + GAP;
    let mut order: Vec<usize> = (0..parts.len()).collect();
    order.sort_by(|a, b| size(*b, D - 1).total_cmp(&size(*a, D - 1)));
    let area: f64 = order.iter().map(|i| size(*i, 0) * size(*i, D - 1)).sum();
    let width = order.iter().map(|i| size(*i, 0)).fold(area.sqrt() * 1.1, f64::max);
    let (mut x, mut top, mut height) = (0.0, 0.0, 0.0);
    for i in order {
        if x > 0.0 && x + size(i, 0) > width * (1.0 + 1e-9) {
            (x, top, height) = (0.0, top - height, 0.0);
        }
        height = size(i, D - 1).max(height);
        // Left in its row, at its top, and around 0 in the depth.
        let shift: [f64; D] = std::array::from_fn(|k| match k {
            0 => x - boxes[i].min[0],
            k if k == D - 1 => top - boxes[i].max[k],
            k => -0.5 * (boxes[i].min[k] + boxes[i].max[k]),
        });
        parts[i].iter_mut().for_each(|p| (0..D).for_each(|k| p[k] += shift[k]));
        x += size(i, 0);
    }
}

/// Places for the vertices of a connected graph: all push each other away, and its edges pull.
fn sprung<const D: usize>(env: &mut Env, near: &[Vec<usize>], edges: &[[usize; 2]]) -> Result<Vec<[f64; D]>> {
    let n = near.len();
    if n == 1 {
        return Ok(vec![[0.0; D]]);
    }
    env.charge((50 * (n + edges.len())) as u64)?;
    let mut p = unfolded::<D>(near);
    // Vertices that look the same from afar start at one place: a small push apart.
    p.iter_mut().enumerate().for_each(|(i, p)| (0..D).for_each(|k| p[k] += 0.2 * (scattered(i * D + k) - 0.5)));
    let turns = if n <= 600 { 240 } else if n <= 3000 { 120 } else { 60 };
    let start = 0.15 * (n as f64).powf(1.0 / D as f64).max(1.0);
    for turn in 0..turns {
        env.charge((n + edges.len()) as u64 * if n <= 600 { n as u64 } else { 100 } / 8)?;
        let mut force = repulsion(&p);
        for [a, b] in edges {
            // Springs pull with the square of their length.
            let d: [f64; D] = std::array::from_fn(|k| p[*b][k] - p[*a][k]);
            let l = d.iter().map(|x| x * x).sum::<f64>().sqrt();
            (0..D).for_each(|k| {
                force[*a][k] += d[k] * l;
                force[*b][k] -= d[k] * l;
            });
        }
        let most = start * (1.0 - turn as f64 / f64::from(turns)).powi(2) + 0.002;
        for (p, f) in p.iter_mut().zip(&force) {
            let size = f.iter().map(|x| x * x).sum::<f64>().sqrt();
            let step = (0.1 * size).min(most) / size.max(1e-12);
            (0..D).for_each(|k| p[k] += step * f[k]);
        }
    }
    let middle: [f64; D] = std::array::from_fn(|k| p.iter().map(|p| p[k]).sum::<f64>() / n as f64);
    Ok(p.into_iter().map(|p| std::array::from_fn(|k| p[k] - middle[k])).collect())
}

fn distance<const D: usize>(a: &[f64; D], b: &[f64; D]) -> f64 {
    a.iter().zip(b).map(|(a, b)| (a - b).powi(2)).sum::<f64>().sqrt()
}

/// The mean length of the edges that have one, 1 without any.
fn mean_edge<const D: usize>(g: &Network, p: &[[f64; D]]) -> f64 {
    let lengths: Vec<f64> = g.edges.iter().map(|(a, b, _)| distance(&p[*a], &p[*b])).filter(|l| *l > 0.0).collect();
    if lengths.is_empty() { 1.0 } else { lengths.iter().sum::<f64>() / lengths.len() as f64 }
}

/// The size of the whole layout.
fn extent<const D: usize>(p: &[[f64; D]]) -> f64 {
    let largest = (0..D).filter_map(|k| hull(p.iter().map(|p| p[k]))).map(|[a, b]| b - a).fold(0.0, f64::max);
    if largest > 0.0 { largest } else { 1.0 }
}

/// What both graph plots read from their options.
struct GraphLook {
    layout: Option<Expr>,
    labels: bool,
    directed: Option<bool>,
    vertex: Vec<Directive>,
    edge: Vec<Directive>,
    colors: Option<ColorMap>,
    size: Option<f64>,
}

impl GraphLook {
    fn read(env: &mut Env, options: &mut Options, labels: bool) -> Result<GraphLook> {
        let labels = match options.take("VertexLabels") {
            Some(Expr::Str(s)) if &*s == "Name" => true,
            Some(e) => expr::yes(&e)?,
            None => labels,
        };
        let colors = if options.given("ColorFunction") { Some(options.color_map(env, ColorMap::Viridis)?) } else { None };
        let mut style = |name| options.take(name).map_or(Ok(Vec::new()), |e| expr::style(&e));
        let (vertex, edge) = (style("VertexStyle")?, style("EdgeStyle")?);
        let directed = options.take("DirectedEdges").map(|e| expr::yes(&e)).transpose()?;
        let size = options.take("VertexSize").map(|e| expr::number(&e)).transpose()?;
        Ok(GraphLook { layout: options.take("GraphLayout"), labels, directed, vertex, edge, colors, size })
    }

    /// The colour of vertex `i`: the maps go from the first to the last.
    fn color(map: &ColorMap, i: usize, n: usize) -> Color {
        map.at(if n > 1 { i as f64 / (n - 1) as f64 } else { 0.5 })
    }
}

fn graph_plot(env: &mut Env, e: &Expr, rest: &[Expr]) -> Result<Graphic> {
    let g = Network::read(e)?;
    let n = g.names.len();
    let mut options = Options::new("GraphPlot", rest)?;
    let look = GraphLook::read(env, &mut options, n <= 40)?;
    let mut frame = Frame2::default();
    options.frame2(&mut frame)?;
    let p = layout::<2>(env, &g, look.layout.clone())?;
    let (edge, whole) = (mean_edge(&g, &p), extent(&p));
    let radius = look.size.map_or_else(|| {
        if look.labels { (0.2 * edge).clamp(0.012 * whole, 0.045 * whole) } else { (0.1 * edge).clamp(0.004 * whole, 0.018 * whole) }
    }, |s| s * edge);

    // Edges between the same two vertices bend apart.
    let mut same: HashMap<(usize, usize), usize> = HashMap::new();
    for (a, b, _) in &g.edges {
        *same.entry((*a.min(b), *a.max(b))).or_default() += 1;
    }
    let mut drawn: HashMap<(usize, usize), usize> = HashMap::new();
    let mut edges = vec![Node2::Style(Directive::Color(Color::from_hex(0x8A94A3))), Node2::Style(Directive::Thickness(Size::Points(if n > 200 { 0.8 } else { 1.4 })))];
    edges.extend(look.edge.iter().cloned().map(Node2::Style));
    for (a, b, directed) in &g.edges {
        let key = (*a.min(b), *a.max(b));
        let k = drawn.entry(key).or_default();
        let place = *k as f64 - 0.5 * (same[&key] - 1) as f64;
        *k += 1;
        if a == b {
            let r = radius * (1.3 + 0.5 * *k as f64);
            edges.push(Node2::Circle(Round { center: [p[*a][0], p[*a][1] + r], radii: [r; 2], arc: None }));
            continue;
        }
        let (from, to) = (p[*a], p[*b]);
        let long = distance(&from, &to).max(f64::MIN_POSITIVE);
        // To one side of the way from the smaller number to the larger, whichever way the edge goes.
        let side = if a < b { 1.0 } else { -1.0 } * 0.36 * place;
        let bend = [0.5 * (from[0] + to[0]) - side * (to[1] - from[1]), 0.5 * (from[1] + to[1]) + side * (to[0] - from[0])];
        let at = |t: f64| -> Point2 { std::array::from_fn(|i| (1.0 - t).powi(2) * from[i] + 2.0 * t * (1.0 - t) * bend[i] + t * t * to[i]) };
        // From the rim of one vertex to that of the other, where the head shows.
        let gap = (radius / long).min(0.4);
        let steps = if place == 0.0 { 1 } else { 16 };
        let line = (0..=steps).map(|k| at(gap + (1.0 - 2.0 * gap) * f64::from(k) / f64::from(steps))).collect();
        edges.push(if look.directed.unwrap_or(*directed) { Node2::Arrow(line) } else { Node2::Line(line) });
    }

    let white = Color::rgb(1.0, 1.0, 1.0);
    let mut vertices: Vec<Node2> = [Directive::Color(Color::of_series(0)), Directive::Edge(Some(white)), Directive::Thickness(Size::Points(1.0))].map(Node2::Style).to_vec();
    vertices.extend(look.vertex.iter().cloned().map(Node2::Style));
    let mut names = vec![Node2::Style(Directive::FontSize(11.0))];
    for (i, at) in p.iter().enumerate() {
        if let Some(map) = &look.colors {
            vertices.push(Node2::Style(Directive::Color(GraphLook::color(map, i, n))));
        }
        vertices.push(Node2::Disk(Round { center: *at, radii: [radius; 2], arc: None }));
        if look.labels {
            let content = g.names[i].clone();
            // A short name fits inside.
            let short = content.to_string().chars().count() <= 3;
            names.push(Node2::Style(Directive::Color(if short { white } else { Color::from_hex(0x808080) })));
            names.push(Node2::Text(Label { content, at: [at[0], at[1] - if short { 0.0 } else { 1.25 * radius }], anchor: [0.0, if short { 0.0 } else { 1.0 }] }));
        }
    }
    let mut nodes = vec![Node2::Group(edges), Node2::Group(vertices)];
    if look.labels {
        nodes.push(Node2::Group(names));
    }
    Ok(Graphic::D2(Graphic2D { nodes, frame }))
}

fn graph_plot_3d(env: &mut Env, e: &Expr, rest: &[Expr]) -> Result<Graphic> {
    let g = Network::read(e)?;
    let n = g.names.len();
    let mut options = Options::new("GraphPlot3D", rest)?;
    let look = GraphLook::read(env, &mut options, false)?;
    let mut frame = Frame3 { boxed: false, ..Default::default() };
    options.frame3(&mut frame)?;
    let p = layout::<3>(env, &g, look.layout.clone())?;
    let (edge, whole) = (mean_edge(&g, &p), extent(&p));
    let radius = look.size.map_or_else(|| (0.14 * edge).clamp(0.004 * whole, 0.035 * whole), |s| s * edge);
    let rod = 0.3 * radius;
    let mut edges = vec![Node3::Style(Directive::Color(Color::from_hex(0x9AA7B8))), Node3::Style(Directive::Thickness(Size::Points(1.0)))];
    edges.extend(look.edge.iter().cloned().map(Node3::Style));
    // Rods as long as there are not too many to tell apart.
    let rods = g.edges.len() <= 4000;
    for (a, b, _) in &g.edges {
        let (from, to) = (p[*a], p[*b]);
        let long = distance(&from, &to);
        if a == b || long == 0.0 {
            continue;
        }
        if look.directed == Some(true) {
            let at = |far: f64| std::array::from_fn(|k| to[k] + (from[k] - to[k]) * (far / long).min(1.0));
            edges.push(Node3::Cone { from: at(3.6 * radius), to: at(radius), radius: 0.9 * radius });
        }
        edges.push(if rods { Node3::Cylinder { from, to, radius: rod } } else { Node3::Line(vec![from, to]) });
    }
    // The colour tells the order of the vertices: in a graph that grew, its age.
    let own = look.vertex.iter().any(|d| matches!(d, Directive::Color(_)));
    let map = look.colors.clone().or((!own).then_some(ColorMap::Viridis));
    let mut vertices: Vec<Node3> = look.vertex.iter().cloned().map(Node3::Style).collect();
    for (i, center) in p.iter().enumerate() {
        if let Some(map) = &map {
            vertices.push(Node3::Style(Directive::Color(GraphLook::color(map, i, n))));
        }
        vertices.push(Node3::Sphere { center: *center, radius });
        if look.labels {
            vertices.push(Node3::Text(Label { content: g.names[i].clone(), at: [center[0], center[1], center[2] + 1.8 * radius], anchor: [0.0, -1.0] }));
        }
    }
    Ok(Graphic::D3(Graphic3D { nodes: vec![Node3::Group(edges), Node3::Group(vertices)], frame }))
}

/// A tree placed with its root at x = 0.
struct Branch {
    label: Expr,
    atom: bool,
    half: f64,
    children: Vec<(f64, Branch)>,
    /// How far the tree reaches to the left and right on each level.
    reach: Vec<[f64; 2]>,
}

fn branch(env: &mut Env, e: &Expr, depth: usize) -> Result<Branch> {
    env.charge(1)?;
    if depth > crate::expr::numeric::MAX_DEPTH {
        return Err(MathsError::TooDeep);
    }
    let (label, parts, atom) = match e {
        Expr::Call(head, args) if head.is_atom() => (head.as_sym().map_or_else(|| (**head).clone(), |h| Expr::string(&names::of_head(h.name()))), args.to_vec(), false),
        Expr::Call(head, args) => (Expr::string("·"), std::iter::once((**head).clone()).chain(args.iter().cloned()).collect(), false),
        Expr::Assoc(pairs) => (Expr::string("object"), pairs.iter().map(|(k, v)| Expr::rule(k.clone(), v.clone())).collect(), false),
        Expr::Graphic(g) => return branch(env, &g.to_expr(), depth),
        _ => match e.items() {
            Some(items) => (Expr::string("list"), items.into_owned(), false),
            None => (e.clone(), Vec::new(), true),
        },
    };
    let half = 0.22 + 0.085 * label.to_string().chars().count() as f64;
    let mut children: Vec<(f64, Branch)> = Vec::with_capacity(parts.len());
    let mut taken: Vec<f64> = Vec::new();
    for part in &parts {
        let child = branch(env, part, depth + 1)?;
        // As close to those before it as every level lets it.
        let at = taken.iter().zip(&child.reach).map(|(right, own)| right + 0.24 - own[0]).fold(f64::NEG_INFINITY, f64::max);
        let at = if at.is_finite() { at } else { 0.0 };
        for (level, own) in child.reach.iter().enumerate() {
            if level < taken.len() { taken[level] = at + own[1] } else { taken.push(at + own[1]) }
        }
        children.push((at, child));
    }
    let middle = if children.is_empty() { 0.0 } else { 0.5 * (children[0].0 + children[children.len() - 1].0) };
    children.iter_mut().for_each(|c| c.0 -= middle);
    let mut reach = vec![[-half, half]];
    for (at, child) in &children {
        for (level, own) in child.reach.iter().enumerate() {
            let own = [at + own[0], at + own[1]];
            match reach.get_mut(level + 1) {
                Some(all) => *all = [all[0].min(own[0]), all[1].max(own[1])],
                None => reach.push(own),
            }
        }
    }
    Ok(Branch { label, atom, half, children, reach })
}

fn tree_form(env: &mut Env, e: &Expr, rest: &[Expr]) -> Result<Graphic> {
    let options = Options::new("TreeForm", rest)?;
    let mut frame = Frame2::default();
    options.frame2(&mut frame)?;
    let root = branch(env, e, 0)?;
    let mut lines = [Directive::Color(Color::from_hex(0x8A94A3)), Directive::Thickness(Size::Points(1.25))].map(Node2::Style).to_vec();
    // Boxes of one kind, then the texts, so that a rule can change either.
    let mut inner = [Directive::Color(Color::from_hex(0xDCE8F8)), Directive::Edge(Some(Color::of_series(0)))].map(Node2::Style).to_vec();
    let mut leaves = [Directive::Color(Color::from_hex(0xFBEBDD)), Directive::Edge(Some(Color::of_series(1)))].map(Node2::Style).to_vec();
    let mut texts = [Directive::Color(Color::from_hex(0x1A1D23)), Directive::FontSize(12.0)].map(Node2::Style).to_vec();
    let mut open = vec![(&root, [0.0, 0.0])];
    while let Some((b, at)) = open.pop() {
        let to = |c: &(f64, Branch)| [at[0] + c.0, at[1] - 1.0];
        lines.extend(b.children.iter().map(|c| Node2::Line(vec![at, to(c)])));
        let shape = Node2::Rectangle { min: [at[0] - b.half, at[1] - 0.2], max: [at[0] + b.half, at[1] + 0.2] };
        if b.atom { leaves.push(shape) } else { inner.push(shape) }
        texts.push(Node2::Text(Label { content: b.label.clone(), at, anchor: [0.0; 2] }));
        open.extend(b.children.iter().map(|c| (&c.1, to(c))));
    }
    Ok(Graphic::D2(Graphic2D { nodes: [lines, inner, leaves, texts].map(Node2::Group).to_vec(), frame }))
}

/// Rectangles for weights in descending order, row by row along the shorter side, each as close to a square as the row
/// allows.
fn squarified(weights: &[f64], [mut min, max]: [Point2; 2]) -> Vec<[Point2; 2]> {
    let mut out = Vec::with_capacity(weights.len());
    let total: f64 = weights.iter().sum();
    let scale = (max[0] - min[0]) * (max[1] - min[1]) / total;
    let mut rest = weights;
    while !rest.is_empty() {
        let size = [max[0] - min[0], max[1] - min[1]];
        // The row stands along the shorter side, `along`.
        let along = usize::from(size[1] < size[0]);
        let side = size[along];
        // The longest shape in a row of these weights.
        let worst = |sum: f64, first: f64, last: f64| {
            let deep = sum * scale / side;
            [first, last].map(|w| w * scale / deep).iter().map(|l| (l / deep).max(deep / l)).fold(0.0, f64::max)
        };
        let (mut count, mut sum) = (1, rest[0]);
        while count < rest.len() && worst(sum + rest[count], rest[0], rest[count]) <= worst(sum, rest[0], rest[count - 1]) {
            sum += rest[count];
            count += 1;
        }
        let deep = if count == rest.len() { size[1 - along] } else { sum * scale / side };
        let mut at = min;
        for w in &rest[..count] {
            let mut far = at;
            far[along] += side * w / sum;
            far[1 - along] += deep;
            out.push([at, far]);
            at[along] = far[along];
        }
        min[1 - along] += deep;
        rest = &rest[count..];
    }
    out
}

/// A weight or a group of them, with a label.
struct Part {
    label: Option<Expr>,
    weight: f64,
    inside: Vec<Part>,
}

fn parts(env: &mut Env, e: &Expr, depth: usize) -> Result<Vec<Part>> {
    if depth > 50 {
        return Err(MathsError::TooDeep);
    }
    let mut out = Vec::new();
    for (label, value) in labelled(e) {
        env.charge(1)?;
        let nested = value.is_list() || matches!(value, Expr::Assoc(_));
        let inside = if nested { parts(env, &value, depth + 1)? } else { Vec::new() };
        let weight = if nested { inside.iter().map(|p| p.weight).sum() } else { Measure::default().read(&value) };
        if !(weight >= 0.0) || !weight.is_finite() {
            return wrong(format!("`{value}` is no weight: a number from 0"));
        }
        out.push(Part { label, weight, inside });
    }
    out.retain(|p| p.weight > 0.0);
    out.sort_by(|a, b| b.weight.total_cmp(&a.weight));
    Ok(out)
}

fn treemap_chart(env: &mut Env, e: &Expr, rest: &[Expr]) -> Result<Graphic> {
    let mut options = Options::new("TreemapChart", rest)?;
    let all = parts(env, e, 0)?;
    if all.is_empty() {
        return wrong("there are no weights to chart");
    }
    let colors = chart_colors(env, &mut options, all.len())?;
    let mut frame = Frame2::default();
    options.frame2(&mut frame)?;
    let white = Color::rgb(1.0, 1.0, 1.0);
    let mut nodes = [Directive::Edge(Some(white)), Directive::Thickness(Size::Points(1.5))].map(Node2::Style).to_vec();
    let mut texts = [Directive::Color(white), Directive::FontSize(12.0)].map(Node2::Style).to_vec();
    fn put(all: &[Part], within: [Point2; 2], color: &dyn Fn(usize) -> Color, nodes: &mut Vec<Node2>, texts: &mut Vec<Node2>) {
        let weights: Vec<f64> = all.iter().map(|p| p.weight).collect();
        for (i, (part, [min, max])) in all.iter().zip(squarified(&weights, within)).enumerate() {
            let own = color(i);
            let n = part.inside.len().max(2) as f64;
            if !part.inside.is_empty() {
                // The parts of a group share its hue.
                put(&part.inside, [min, max], &|k| own.mix(Color::rgb(1.0, 1.0, 1.0), 0.4 * k as f64 / n), nodes, texts);
            } else {
                nodes.push(Node2::Style(Directive::Color(own)));
                nodes.push(Node2::Rectangle { min, max });
            }
            let Some(content) = part.label.clone() else { continue };
            // A group's name stands in its corner, a part's in the middle if it fits.
            let group = !part.inside.is_empty();
            let wide = 0.013 * content.to_string().chars().count() as f64;
            if max[0] - min[0] > wide && max[1] - min[1] > 0.04 {
                let (at, anchor) = if group { ([min[0] + 0.008, max[1] - 0.008], [-1.0, 1.0]) } else { ([0.5 * (min[0] + max[0]), 0.5 * (min[1] + max[1])], [0.0; 2]) };
                texts.push(Node2::Text(Label { content, at, anchor }));
            }
        }
    }
    let color = |i: usize| colors.as_ref().map_or_else(|| Color::of_series(i), |c| c[i]);
    put(&all, [[0.0; 2], [1.0, 0.618]], &color, &mut nodes, &mut texts);
    let mut nodes = vec![Node2::Group(nodes)];
    if texts.len() > 2 {
        nodes.push(Node2::Group(texts));
    }
    Ok(Graphic::D2(Graphic2D { nodes, frame }))
}

fn cell(e: &Expr) -> Cell {
    match e {
        Expr::Graphic(g) => Cell::Graphic(g.clone()),
        _ if e.is_sym("Null") => Cell::Empty,
        _ => Cell::Value(e.clone()),
    }
}

fn table(mut rows: Vec<Vec<Cell>>, options: Options, framed: bool) -> Result<Graphic> {
    let mut frame = Frame2 { frame: framed, ..Default::default() };
    options.frame2(&mut frame)?;
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0).max(1);
    rows.iter_mut().for_each(|r| r.resize(columns, Cell::Empty));
    Ok(Graphic::Grid(GraphicGrid { columns, cells: rows.concat(), title: frame.title, framed: frame.frame }))
}

/// The columns and rows of records: associations with the same or different keys, or a table.
fn records(e: &Expr) -> Option<(Vec<Expr>, Vec<Vec<Cell>>)> {
    if let Expr::Table(t) = e {
        return Some((t.columns.iter().map(|c| Expr::Str(c.clone())).collect(), t.rows.iter().map(|r| r.iter().map(cell).collect()).collect()));
    }
    let one = std::slice::from_ref(e);
    let items = if matches!(e, Expr::Assoc(_)) { one.to_vec() } else { each(e) };
    let rows: Vec<&[(Expr, Expr)]> = items.iter().map(|r| if let Expr::Assoc(pairs) = r { Some(&**pairs) } else { None }).collect::<Option<_>>()?;
    let mut columns: Vec<Expr> = Vec::new();
    let mut at: HashMap<&Expr, usize> = HashMap::new();
    for (key, _) in rows.iter().copied().flatten() {
        at.entry(key).or_insert_with(|| {
            columns.push(key.clone());
            columns.len() - 1
        });
    }
    let cells = rows.iter().map(|r| {
        let mut row = vec![Cell::Empty; columns.len()];
        r.iter().for_each(|(k, v)| row[at[k]] = cell(v));
        row
    }).collect();
    Some((columns, cells))
}

fn table_form(env: &mut Env, e: &Expr, rest: &[Expr]) -> Result<Graphic> {
    let mut options = Options::new("TableForm", rest)?;
    // Alone, `Automatic` numbers both the rows and the columns.
    let both = || Expr::list([Expr::sym("Automatic"), Expr::sym("Automatic")]);
    let numbered_all = options.given("TableHeadings").then(both);
    let headings = options.take("TableHeadings").or(numbered_all);
    let (mut columns, mut rows) = match records(e).filter(|r| !r.0.is_empty()) {
        Some((columns, rows)) => (columns, rows),
        None => (Vec::new(), each(e).iter().map(|r| each(r).iter().map(cell).collect()).collect()),
    };
    env.charge(rows.iter().map(|r| r.len() as u64).sum())?;
    let width = rows.iter().map(Vec::len).max().unwrap_or(0);
    let numbered = |e: &Expr, n: usize| -> Vec<Expr> {
        if e.is_sym("None") { Vec::new() } else if e.is_sym("Automatic") { (1..=n).map(|i| Expr::int(i as i64)).collect() } else { each(e) }
    };
    let mut names = Vec::new();
    if let Some(e) = headings {
        let given = each(&e);
        names = given.first().map_or_else(Vec::new, |r| numbered(r, rows.len()));
        if let Some(c) = given.get(1) {
            columns = numbered(c, width);
        }
    }
    if !names.is_empty() {
        for (i, row) in rows.iter_mut().enumerate() {
            row.insert(0, names.get(i).map_or(Cell::Empty, cell));
        }
    }
    if !columns.is_empty() {
        let corner = (!names.is_empty()).then_some(Cell::Empty);
        rows.insert(0, corner.into_iter().chain(columns.iter().map(cell)).collect());
    }
    table(rows, options, false)
}

fn dataset(env: &mut Env, e: &Expr, rest: &[Expr]) -> Result<Graphic> {
    let options = Options::new("Dataset", rest)?;
    let Some((columns, mut rows)) = records(e) else {
        return table(each(e).iter().map(|r| each(r).iter().map(cell).collect()).collect(), options, true);
    };
    env.charge((columns.len() * rows.len()) as u64)?;
    rows.insert(0, columns.iter().map(cell).collect());
    table(rows, options, true)
}
