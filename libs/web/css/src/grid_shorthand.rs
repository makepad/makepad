#![forbid(unsafe_code)]
//! CSS Grid Layout Level 1 §7.2.4 (`grid-template`), §7.4 (`grid`) and Grid 3 `grid-lanes`
//! shorthand parsing, validation, expansion, and canonical CSSOM serialization.

use crate::layout_props::{parse_grid_template_areas_dims, parse_line_names, parse_template, parse_track_size, GridAutoFlow};
use crate::prop_id::PropId;
use crate::shorthand::{ident_in, ident_tok, keyword_tokens, trim, Longhand};
use crate::tokenizer::{quoted_string, tokenize, Token};
use crate::values::{comp_ident, components, split_components, LengthCtx};
use makepad_compact_str::CompactStr;

#[path = "subgrid_cssom.rs"]
mod subgrid_cssom;
pub use subgrid_cssom::{GridContext, SubgridLineList};
pub(crate) use subgrid_cssom::{copy_subgrid, finish_subgrid, grid_context, parse_subgrid_line_list, resolved_subgrid, set_subgrid};

/// Splits `v` at the single top-level `/` token, returning `None` if more than one `/` appears.
fn split_single_slash(v: &[Token]) -> Option<(&[Token], Option<&[Token]>)> {
    let mut slash = None;
    // A `/` inside a function or block, as in `calc(85px / 2)`, is not a separator.
    let mut depth = 0usize;
    for (i, t) in v.iter().enumerate() {
        if t.is_open() {
            depth += 1;
        } else if matches!(t, Token::RightParen | Token::RightBracket | Token::RightBrace) {
            depth = depth.saturating_sub(1);
        } else if depth == 0 && *t == Token::Delim('/') {
            if slash.is_some() {
                return None;
            }
            slash = Some(i);
        }
    }
    Some(match slash {
        Some(i) => (trim(&v[..i]), Some(trim(&v[i + 1..]))),
        None => (trim(v), None),
    })
}

fn is_bracket(c: &[Token]) -> bool {
    matches!(c, [Token::LeftBracket, .., Token::RightBracket])
}

/// Validates an `<explicit-track-list>` (`[ <line-names>? <track-size> ]+ <line-names>?`, no `repeat()`).
fn valid_explicit_track_list(v: &[Token], ctx: &LengthCtx) -> bool {
    let mut prev_names = false;
    let mut track_count = 0usize;
    for c in components(v) {
        if is_bracket(c) {
            if prev_names || parse_line_names(c).is_none() {
                return false;
            }
            prev_names = true;
        } else {
            prev_names = false;
            if parse_track_size(c, ctx).is_none() {
                return false;
            }
            track_count += 1;
        }
    }
    track_count > 0
}

fn push_names_tokens(names: &[String], out: &mut Vec<Token>) {
    if names.is_empty() {
        return;
    }
    if !out.is_empty() {
        out.push(Token::Whitespace);
    }
    out.push(Token::LeftBracket);
    for (i, n) in names.iter().enumerate() {
        if i > 0 {
            out.push(Token::Whitespace);
        }
        out.push(Token::Ident(n.as_str().into()));
    }
    out.push(Token::RightBracket);
}

/// Parses the `<string>`-based form of `grid-template`:
/// `[ <line-names>? <string> <track-size>? <line-names>? ]+ [ / <explicit-track-list> ]?`.
fn parse_template_areas_form(lhs: &[Token], rhs: Option<&[Token]>, ctx: &LengthCtx) -> Option<(Vec<Token>, Vec<Token>, Vec<Token>)> {
    if let Some(cols) = rhs {
        if cols.is_empty() || !valid_explicit_track_list(cols, ctx) {
            return None;
        }
    }
    let comps = split_components(lhs);
    if comps.is_empty() {
        return None;
    }
    let mut i = 0;
    let mut area_tokens: Vec<Token> = Vec::new();
    // `pending_names` merges trailing line names of row k with leading line names of row k+1.
    let mut pending_names: Vec<String> = Vec::new();
    let mut row_tokens: Vec<Token> = Vec::new();
    let mut row_count = 0usize;

    while i < comps.len() {
        // Optional leading `<line-names>` (at most one bracket group per row start).
        if is_bracket(comps[i]) {
            let names = parse_line_names(comps[i])?;
            pending_names.extend(names);
            i += 1;
        }
        // Required `<string>`.
        let [Token::String(row_str)] = *comps.get(i)? else { return None };
        i += 1;
        if !area_tokens.is_empty() {
            area_tokens.push(Token::Whitespace);
        }
        area_tokens.push(Token::String(row_str.clone()));
        row_count += 1;

        push_names_tokens(&pending_names, &mut row_tokens);
        pending_names.clear();

        // Optional single `<track-size>` (defaults to `auto`).
        let size_toks: Vec<Token> = match comps.get(i) {
            Some(c) if !is_bracket(c) && !matches!(*c, [Token::String(_)]) => {
                parse_track_size(c, ctx)?;
                i += 1;
                c.to_vec()
            }
            _ => ident_tok("auto"),
        };
        if !row_tokens.is_empty() {
            row_tokens.push(Token::Whitespace);
        }
        row_tokens.extend(size_toks);

        // Optional trailing `<line-names>` (at most one bracket group per row end).
        if let Some(c) = comps.get(i) {
            if is_bracket(c) {
                let names = parse_line_names(c)?;
                pending_names.extend(names);
                i += 1;
            }
        }
    }
    if row_count == 0 {
        return None;
    }
    push_names_tokens(&pending_names, &mut row_tokens);
    // Validate rectangular area grammar.
    parse_grid_template_areas_dims(&area_tokens)?;
    let col_tokens = match rhs {
        Some(c) => c.to_vec(),
        None => ident_tok("none"),
    };
    Some((row_tokens, col_tokens, area_tokens))
}

/// Parses CSS Grid 2 `subgrid <line-name-list>?`, returning its canonical CSSOM
/// serialization (identifiers escaped).
pub(crate) fn parse_subgrid_template(v: &[Token]) -> Option<String> {
    parse_subgrid_line_list(v).map(|list| list.to_css_escaped())
}

/// Expands `grid-template` into `[GridTemplateRows, GridTemplateColumns, GridTemplateAreas]`.
pub(crate) fn expand_grid_template(value: &[Token], out: &mut Vec<Longhand>) -> bool {
    use PropId as P;
    let ctx = LengthCtx::default();
    let v = trim(value);
    if ident_in(v, &["none"]) {
        out.push((P::GridTemplateRows, ident_tok("none")));
        out.push((P::GridTemplateColumns, ident_tok("none")));
        out.push((P::GridTemplateAreas, ident_tok("none")));
        return true;
    }
    let Some((lhs, rhs)) = split_single_slash(v) else { return false };
    if lhs.is_empty() {
        return false;
    }
    let has_string = lhs.iter().any(|t| matches!(t, Token::String(_)));
    if has_string {
        let Some((rows, cols, areas)) = parse_template_areas_form(lhs, rhs, &ctx) else { return false };
        out.push((P::GridTemplateRows, rows));
        out.push((P::GridTemplateColumns, cols));
        out.push((P::GridTemplateAreas, areas));
        return true;
    }
    let Some(rhs) = rhs.filter(|r| !r.is_empty()) else { return false };
    let valid_side = |s: &[Token]| parse_template(s, &ctx).is_some() || parse_subgrid_template(s).is_some();
    if !valid_side(lhs) || !valid_side(rhs) {
        return false;
    }
    out.push((P::GridTemplateRows, lhs.to_vec()));
    out.push((P::GridTemplateColumns, rhs.to_vec()));
    out.push((P::GridTemplateAreas, ident_tok("none")));
    true
}

/// Parses `[ auto-flow && dense? ] <'grid-auto-tracks'>?`, returning `(dense, track_tokens)`.
fn parse_auto_flow_side(side: &[Token], ctx: &LengthCtx) -> Option<(bool, Vec<Token>)> {
    let mut parts = components(side).peekable();
    let auto_first = parts.next_if(|part| ident_in(part, &["auto-flow"])).is_some();
    let dense = parts.next_if(|part| ident_in(part, &["dense"])).is_some();
    if !auto_first && parts.next_if(|part| ident_in(part, &["auto-flow"])).is_none() {
        return None;
    }
    let mut tracks = Vec::new();
    for part in parts {
        if part.first() == Some(&Token::LeftBracket) { return None; }
        parse_track_size(part, ctx)?;
        if !tracks.is_empty() { tracks.push(Token::Whitespace); }
        tracks.extend_from_slice(part);
    }
    if tracks.is_empty() { tracks = ident_tok("auto"); }
    Some((dense, tracks))
}

/// Expands `grid` into all 6 grid template + auto longhands.
pub(crate) fn expand_grid(value: &[Token], out: &mut Vec<Longhand>) -> bool {
    use PropId as P;
    let ctx = LengthCtx::default();
    let v = trim(value);
    if let Some((lhs, Some(rhs))) = split_single_slash(v) {
        let auto = match (parse_auto_flow_side(lhs, &ctx), parse_auto_flow_side(rhs, &ctx)) {
            (Some(_), Some(_)) => return false,
            (Some(side), None) => Some((false, side, rhs)),
            (None, Some(side)) => Some((true, side, lhs)),
            (None, None) => None,
        };
        if let Some((columns, (dense, tracks), template)) = auto {
            if template.is_empty() || parse_template(template, &ctx).is_none() { return false; }
            let (rows, cols, auto_rows, auto_cols) = if columns {
                (template.to_vec(), ident_tok("none"), ident_tok("auto"), tracks)
            } else {
                (ident_tok("none"), template.to_vec(), tracks, ident_tok("auto"))
            };
            let flow = keyword_tokens(GridAutoFlow::from_flags(columns, dense).css());
            out.push((P::GridTemplateRows, rows));
            out.push((P::GridTemplateColumns, cols));
            out.push((P::GridTemplateAreas, ident_tok("none")));
            out.push((P::GridAutoFlow, flow));
            out.push((P::GridAutoRows, auto_rows));
            out.push((P::GridAutoColumns, auto_cols));
            return true;
        }
    }
    let start = out.len();
    if !expand_grid_template(v, out) {
        out.truncate(start);
        return false;
    }
    out.push((P::GridAutoFlow, ident_tok("row")));
    out.push((P::GridAutoRows, ident_tok("auto")));
    out.push((P::GridAutoColumns, ident_tok("auto")));
    true
}

/// Pair each explicit track with its leading names, keeping a trailing group.
fn decompose_explicit_tracks(s: &str) -> Option<(Vec<(Option<String>, String)>, Option<String>)> {
    let tokens = tokenize(s);
    let mut tracks = Vec::new();
    let mut pending = None;
    for c in components(&tokens) {
        if let [Token::LeftBracket, inner @ .., Token::RightBracket] = c {
            if let Some(names) = crate::cssom_specified::grid_line_names(inner) {
                pending = Some(names);
            }
        } else {
            if matches!(c.first(), Some(Token::Function(n)) if n.eq_ignore_ascii_case("repeat")) || ident_in(c, &["none"]) {
                return None;
            }
            tracks.push((pending.take(), crate::cssom_specified::ser_grid_track_item(c)));
        }
    }
    (!tracks.is_empty()).then_some((tracks, pending))
}

/// Rebuilds the `grid-template` shorthand from its 3 serialized longhand strings.
pub(crate) fn rebuild_grid_template(rows: &str, cols: &str, areas: &str) -> String {
    if areas == "none" {
        if rows == "none" && cols == "none" {
            return "none".to_owned();
        }
        return format!("{rows} / {cols}");
    }
    let Some((tracks, trailing)) = decompose_explicit_tracks(rows) else { return String::new() };
    if cols != "none" && decompose_explicit_tracks(cols).is_none() {
        return String::new();
    }
    let tokens = tokenize(areas);
    let mut area_rows = components(&tokens).filter_map(|c| match c {
        [Token::String(s)] => Some(s),
        _ => None,
    });
    let mut parts = Vec::new();
    for (leading, size) in tracks {
        let Some(row) = area_rows.next() else { return String::new() };
        parts.extend(leading);
        parts.push(quoted_string(row));
        if size != "auto" { parts.push(size); }
    }
    if area_rows.next().is_some() { return String::new(); }
    parts.extend(trailing);
    let lhs = parts.join(" ");
    if cols == "none" {
        lhs
    } else {
        format!("{lhs} / {cols}")
    }
}

/// Rebuilds the `grid` shorthand from its 6 serialized longhand strings (CSS Grid 1 §7.4).
pub(crate) fn rebuild_grid(rows: &str, cols: &str, areas: &str, flow: &str, auto_rows: &str, auto_cols: &str) -> String {
    if flow == "row" && auto_rows == "auto" && auto_cols == "auto" {
        return rebuild_grid_template(rows, cols, areas);
    }
    if areas != "none" {
        return String::new();
    }
    match flow {
        "row" | "dense" => {
            if rows != "none" || auto_cols != "auto" {
                return String::new();
            }
            let af = if flow == "dense" { "auto-flow dense" } else { "auto-flow" };
            if auto_rows == "auto" {
                format!("{af} / {cols}")
            } else {
                format!("{af} {auto_rows} / {cols}")
            }
        }
        "column" | "column dense" => {
            if cols != "none" || auto_rows != "auto" {
                return String::new();
            }
            let af = if flow == "column dense" { "auto-flow dense" } else { "auto-flow" };
            if auto_cols == "auto" {
                format!("{rows} / {af}")
            } else {
                format!("{rows} / {af} {auto_cols}")
            }
        }
        _ => String::new(),
    }
}

/// The cells of one `grid-template-areas` row string: name runs and `.` runs.
fn area_cells(row: &str) -> Vec<&str> {
    let mut cells = Vec::new();
    let mut start = None;
    let mut dots = false;
    for (i, ch) in row.char_indices() {
        let kind = (!ch.is_whitespace()).then_some(ch == '.');
        if start.is_some() && kind != Some(dots) {
            cells.push(&row[start.take().unwrap_or(i)..i]);
        }
        if let (None, Some(d)) = (start, kind) {
            start = Some(i);
            dots = d;
        }
    }
    cells.extend(start.map(|i| &row[i..]));
    cells
}

/// Expands Grid 3 `grid-lanes`: `<'grid-template-areas'>? || <track-list>? ||
/// <'grid-lanes-direction'>?` into `[GridTemplateColumns, GridTemplateRows, GridTemplateAreas,
/// GridLanesDirection]`. The tracks size the lanes' axis: rows for `row`, otherwise columns, and
/// a `row` lane's one area string turns into one single-cell row per cell.
pub(crate) fn expand_grid_lanes(value: &[Token], out: &mut Vec<Longhand>) -> bool {
    use PropId as P;
    let v = trim(value);
    let comps = split_components(v);
    if comps.is_empty() {
        return false;
    }
    let none = ident_tok("none");
    let (mut areas, mut tracks, mut dir): (Option<CompactStr>, Vec<&[Token]>, Vec<&[Token]>) = (None, Vec::new(), Vec::new());
    let (mut seen, mut last) = ([false; 3], usize::MAX);
    if !ident_in(v, &["none"]) {
        for c in &comps {
            let kind = match (c, comp_ident(c).map(str::to_ascii_lowercase).as_deref()) {
                ([Token::String(s)], _) => {
                    areas = Some(s.clone());
                    0
                }
                (_, Some("normal" | "row" | "column" | "fill-reverse" | "track-reverse")) => 2,
                (_, Some("none" | "subgrid")) => return false,
                _ => 1,
            };
            // Each component group is written once, as one run (`||`).
            if kind != last && std::mem::replace(&mut seen[kind], true) || kind == 0 && last == 0 {
                return false;
            }
            last = kind;
            match kind {
                1 => tracks.push(c),
                2 => dir.push(c),
                _ => {}
            }
        }
    }
    let join = |parts: &[&[Token]]| parts.join(&Token::Whitespace);
    let dir = if dir.is_empty() { ident_tok("column") } else { join(&dir) };
    let tracks = if tracks.is_empty() { none.clone() } else { join(&tracks) };
    let areas_tok = areas.as_ref().map(|s| vec![Token::String(s.clone())]);
    if !crate::cssom::longhand_valid(P::GridLanesDirection, &dir)
        || !crate::cssom::longhand_valid(P::GridTemplateColumns, &tracks)
        || areas_tok.as_ref().is_some_and(|a| !crate::cssom::longhand_valid(P::GridTemplateAreas, a))
    {
        return false;
    }
    let row = matches!(dir.first(), Some(Token::Ident(d)) if d.eq_ignore_ascii_case("row"));
    let areas = match areas {
        None => none.clone(),
        Some(s) if row => {
            let strings: Vec<Vec<Token>> = area_cells(&s).into_iter().map(|c| vec![Token::String(c.into())]).collect();
            strings.join(&Token::Whitespace)
        }
        Some(s) => vec![Token::String(s)],
    };
    let (cols, rows) = if row { (none, tracks) } else { (tracks, none) };
    out.extend([(P::GridTemplateColumns, cols), (P::GridTemplateRows, rows), (P::GridTemplateAreas, areas), (P::GridLanesDirection, dir)]);
    true
}

/// Serializes `grid-lanes` from its longhands as `<areas>? <tracks>? <direction>`, or `""` when
/// the areas are not one string along the lanes' axis.
pub(crate) fn format_grid_lanes_shorthand(cols: &str, rows: &str, areas: &str, dir: &str) -> String {
    let row = dir.split_whitespace().next() == Some("row");
    let tracks = if row { rows } else { cols };
    let mut parts = Vec::new();
    if areas != "none" {
        let strings: Vec<CompactStr> = tokenize(areas)
            .into_iter()
            .filter_map(|t| if let Token::String(s) = t { Some(s) } else { None })
            .collect();
        let cells: Vec<Vec<&str>> = strings.iter().map(|s| area_cells(s)).collect();
        let joined = match cells.as_slice() {
            [one] if !row => one.join(" "),
            _ if row && cells.iter().all(|c| c.len() == 1) => cells.iter().map(|c| c[0]).collect::<Vec<_>>().join(" "),
            _ => return String::new(),
        };
        parts.push(quoted_string(&joined));
    }
    if tracks != "none" {
        parts.push(tracks.to_owned());
    }
    parts.push(dir.to_owned());
    parts.join(" ")
}

/// Canonical specified-value serialization for `grid-template`, `grid` or `grid-lanes` directly from tokens.
pub(crate) fn serialize_grid_shorthand(prop: &str, toks: &[Token]) -> Option<String> {
    let mut expanded = Vec::new();
    let ok = match prop {
        "grid-template" => expand_grid_template(toks, &mut expanded),
        "grid-lanes" => expand_grid_lanes(toks, &mut expanded),
        _ => expand_grid(toks, &mut expanded),
    };
    if !ok { return None; }
    // `grid` has the longest expansion, three template and three auto properties.
    let mut parts: [String; 6] = Default::default();
    let values = parts.get_mut(..expanded.len())?;
    for (value, (id, tokens)) in values.iter_mut().zip(expanded) {
        *value = crate::cssom::specified_longhand(id, trim(&tokens));
    }
    format_shorthand(prop, values)
}

/// Both an authored shorthand and a set of declared longhands use this order.
pub(crate) fn format_shorthand(prop: &str, values: &[String]) -> Option<String> {
    Some(match (prop, values) {
        ("grid-template", [rows, cols, areas]) => rebuild_grid_template(rows, cols, areas),
        ("grid-lanes", [cols, rows, areas, direction]) => format_grid_lanes_shorthand(cols, rows, areas, direction),
        ("grid", [rows, cols, areas, flow, auto_rows, auto_cols]) => rebuild_grid(rows, cols, areas, flow, auto_rows, auto_cols),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use crate::ua::tests::{read, El};
    use crate::{get_inline_property, parse_inline_style, StyleEngine};

    #[test]
    fn grid_flow_axes_and_inherited_repeat_names() {
        let engine = StyleEngine::new();
        for (value, text, flow) in [
            ("dense auto-flow 4px / 1fr", "auto-flow dense 4px / 1fr", "dense"),
            ("1fr / auto-flow dense 4px", "1fr / auto-flow dense 4px", "column dense"),
            ("2fr / auto-flow", "2fr / auto-flow", "column"),
        ] {
            let css = format!("grid: {value}");
            assert_eq!(get_inline_property(&css, "grid"), text);
            let style = engine.compute_style(El("div"), None, &parse_inline_style(&css), Default::default());
            assert_eq!(read(&style, "grid-auto-flow"), flow);
        }
        for bad in ["auto-flow / auto-flow", "1px / dense", "auto-flow [named] 1px / 2px"] {
            assert_eq!(get_inline_property(&format!("grid: {bad}"), "grid"), "", "{bad}");
        }
        let cols = "repeat(2, 1px [mid] 2px [tail]) 3px repeat(1, [lead] 4px)";
        let rows = "repeat(3, [row] 5px)";
        let css = parse_inline_style(&format!("grid-template-columns: {cols}; grid-template-rows: {rows}"));
        let parent = engine.compute_style(El("div"), None, &css, Default::default());
        let child = parse_inline_style("grid-template-columns: inherit; grid-template-rows: inherit");
        let child = engine.compute_style(El("div"), Some(&parent), &child, Default::default());
        assert_eq!(read(&child, "grid-template-columns"), cols);
        assert_eq!(read(&child, "grid-template-rows"), rows);
    }

    #[test]
    fn slash_inside_a_function_does_not_split_the_grid_shorthands() {
        for prop in ["grid-template", "grid"] {
            let decl = format!("{prop}: calc(40px / 2) / calc(85px / 2) 5px");
            let style = StyleEngine::new().compute_style(El("div"), None, &parse_inline_style(&decl), Default::default());
            assert_eq!(read(&style, "grid-template-rows"), "20px", "{decl}");
            assert_eq!(read(&style, "grid-template-columns"), "42.5px 5px", "{decl}");
        }
        let areas = r#"grid-template: "a" calc(40px / 2) / calc(85px / 2)"#;
        assert_ne!(get_inline_property(areas, "grid-template-columns"), "", "the areas form too");
        assert_eq!(get_inline_property("grid-template: 1px / 2px / 3px", "grid-template-columns"), "", "two separators stay invalid");
    }

    #[test]
    fn grid_lanes_expands_along_its_axis_and_serializes_canonically() {
        let get = |decl: &str, prop: &str| get_inline_property(decl, prop);
        let decl = r#"grid-lanes: row fill-reverse 20% 40% "b a""#;
        let longhands = ["grid-template-columns", "grid-template-rows", "grid-template-areas", "grid-lanes-direction"];
        let expanded: Vec<String> = longhands.iter().map(|p| get(decl, p)).collect();
        assert_eq!(expanded, ["none", "20% 40%", r#""b" "a""#, "row fill-reverse"], "a row lane transposes its areas");
        assert_eq!(get(decl, "grid-lanes"), r#""b a" 20% 40% row fill-reverse"#, "specified shorthand order");
        assert_eq!(get("grid-lanes: 100px 200px", "grid-template-columns"), "100px 200px", "column is the default axis");
        assert_eq!(get("grid-lanes: none", "grid-lanes-direction"), "column");
        let combined = r#"grid-template-rows: 10% 20% 40%; grid-template-columns: none; grid-template-areas: "a" "b" "c"; grid-lanes-direction: row fill-reverse track-reverse"#;
        assert_eq!(get(combined, "grid-lanes"), r#""a b c" 10% 20% 40% row fill-reverse track-reverse"#, "from longhands");
        let multi_row = r#"grid-template-columns: 1fr; grid-template-rows: none; grid-template-areas: "a" "b"; grid-lanes-direction: column"#;
        assert_eq!(get(multi_row, "grid-lanes"), "", "areas off the lanes' axis have no shorthand form");
        for bad in [r#""a a" 1fr normal track-reverse"#, r#"10px 20px "a a" "b b" row"#, "[one] 10px [two] [three]", "10px row 20px", "fit-content(-10px)"] {
            assert_eq!(get(&format!("grid-lanes: {bad}"), "grid-lanes"), "", "{bad} is invalid");
        }
        let computed = |decl: &str| {
            let s = StyleEngine::new().compute_style(El("div"), None, &parse_inline_style(decl), Default::default());
            (read(&s, "grid-lanes"), read(&s, "grid-lanes-direction"))
        };
        assert_eq!(computed("grid-lanes: 8px column track-reverse fill-reverse"),
            ("8px column fill-reverse track-reverse".into(), "column fill-reverse track-reverse".into()), "computed flag order");
        assert_eq!(computed(r#"grid-lanes: "a b c" row track-reverse 1fr 2fr 3fr"#).0, r#""a b c" 1fr 2fr 3fr row track-reverse"#);
    }
}
