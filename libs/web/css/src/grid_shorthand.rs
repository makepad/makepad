//! CSS Grid Layout Level 1 §7.2.4 (`grid-template`), §7.4 (`grid`) and Grid 3 `grid-lanes`
//! shorthand parsing, validation, expansion, and canonical CSSOM serialization.
#![forbid(unsafe_code)]

use crate::layout_props::{parse_grid_template_areas_dims, parse_line_names, parse_template, parse_track_size, parse_track_sizes};
use crate::prop_id::PropId;
use crate::shorthand::{ident_in, ident_tok, trim, Longhand};
use crate::tokenizer::{serialize, tokenize, Token};
use crate::values::{comp_ident, split_components, LengthCtx};

/// Splits `v` at the single top-level `/` token, returning `None` if more than one `/` appears.
fn split_single_slash(v: &[Token]) -> Option<(&[Token], Option<&[Token]>)> {
    let mut slash = None;
    for (i, t) in v.iter().enumerate() {
        if *t == Token::Delim('/') {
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
    let comps = split_components(v);
    let mut prev_names = false;
    let mut track_count = 0usize;
    for c in comps {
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
        out.push(Token::Ident(n.clone()));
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

/// Parses CSS Grid 2 `subgrid <line-name-list>?`, returning its canonical serialization.
pub(crate) fn parse_subgrid_template(v: &[Token]) -> Option<String> {
    let comps = split_components(v);
    let (first, rest) = comps.split_first()?;
    if !ident_in(first, &["subgrid"]) {
        return None;
    }
    let fmt_bracket = |c: &[Token]| -> Option<String> {
        let names = parse_line_names(c)?;
        Some(if names.is_empty() { "[]".to_owned() } else { format!("[{}]", names.join(" ")) })
    };
    let mut parts = vec!["subgrid".to_owned()];
    let mut has_auto_fill = false;
    for c in rest {
        if is_bracket(c) {
            parts.push(fmt_bracket(c)?);
        } else if let Some((name, args)) = crate::values::comp_function(c) {
            if !name.eq_ignore_ascii_case("repeat") {
                return None;
            }
            let rparts = crate::values::split_commas(args);
            let [cnt_tok, list_tok] = rparts.as_slice() else { return None };
            let cnt_t = trim(cnt_tok);
            let cnt_s = if ident_in(cnt_t, &["auto-fill"]) {
                if has_auto_fill {
                    return None;
                }
                has_auto_fill = true;
                "auto-fill".to_owned()
            } else {
                let n = crate::calc::parse_integer(cnt_t, &LengthCtx::default())?;
                if n < 1 {
                    return None;
                }
                n.to_string()
            };
            let list_comps = split_components(list_tok);
            if list_comps.is_empty() {
                return None;
            }
            let mut brackets = Vec::with_capacity(list_comps.len());
            for b in list_comps {
                if !is_bracket(b) {
                    return None;
                }
                brackets.push(fmt_bracket(b)?);
            }
            parts.push(format!("repeat({cnt_s}, {})", brackets.join(" ")));
        } else {
            return None;
        }
    }
    Some(parts.join(" "))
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
    let comps = split_components(side);
    if comps.is_empty() {
        return None;
    }
    let mut i = 0;
    let mut saw_af = false;
    let mut dense = false;
    while i < comps.len() && i < 2 {
        if !saw_af && ident_in(comps[i], &["auto-flow"]) {
            saw_af = true;
            i += 1;
        } else if !dense && ident_in(comps[i], &["dense"]) {
            dense = true;
            i += 1;
        } else {
            break;
        }
    }
    if !saw_af {
        return None;
    }
    if i == comps.len() {
        return Some((dense, ident_tok("auto")));
    }
    let mut track_toks = Vec::new();
    for (k, c) in comps[i..].iter().enumerate() {
        if k > 0 {
            track_toks.push(Token::Whitespace);
        }
        track_toks.extend_from_slice(c);
    }
    parse_track_sizes(&track_toks, ctx, false)?;
    Some((dense, track_toks))
}

/// Expands `grid` into all 6 grid template + auto longhands.
pub(crate) fn expand_grid(value: &[Token], out: &mut Vec<Longhand>) -> bool {
    use PropId as P;
    let ctx = LengthCtx::default();
    let v = trim(value);
    if let Some((lhs, Some(rhs))) = split_single_slash(v) {
        let lhs_af = parse_auto_flow_side(lhs, &ctx);
        let rhs_af = parse_auto_flow_side(rhs, &ctx);
        if lhs_af.is_some() && rhs_af.is_some() {
            return false;
        }
        if let Some((dense, auto_rows)) = lhs_af {
            if rhs.is_empty() || parse_template(rhs, &ctx).is_none() {
                return false;
            }
            out.push((P::GridTemplateRows, ident_tok("none")));
            out.push((P::GridTemplateColumns, rhs.to_vec()));
            out.push((P::GridTemplateAreas, ident_tok("none")));
            out.push((P::GridAutoFlow, if dense { vec![Token::Ident("dense".into())] } else { ident_tok("row") }));
            out.push((P::GridAutoRows, auto_rows));
            out.push((P::GridAutoColumns, ident_tok("auto")));
            return true;
        }
        if let Some((dense, auto_cols)) = rhs_af {
            if lhs.is_empty() || parse_template(lhs, &ctx).is_none() {
                return false;
            }
            out.push((P::GridTemplateRows, lhs.to_vec()));
            out.push((P::GridTemplateColumns, ident_tok("none")));
            out.push((P::GridTemplateAreas, ident_tok("none")));
            out.push((
                P::GridAutoFlow,
                if dense {
                    vec![Token::Ident("column".into()), Token::Whitespace, Token::Ident("dense".into())]
                } else {
                    ident_tok("column")
                },
            ));
            out.push((P::GridAutoRows, ident_tok("auto")));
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

/// Parses a serialized explicit track list into `(leading_names_per_track, track_strings, trailing_names)`.
/// Returns `None` if `repeat()` appears or syntax is not an explicit track list.
fn decompose_explicit_tracks(s: &str) -> Option<(Vec<Option<String>>, Vec<String>, Option<String>)> {
    let toks = tokenize(s);
    let comps = split_components(&toks);
    let mut names_before: Vec<Option<String>> = Vec::new();
    let mut tracks: Vec<String> = Vec::new();
    let mut pending: Option<String> = None;
    for c in comps {
        if let [Token::LeftBracket, inner @ .., Token::RightBracket] = c {
            let inner_comps = split_components(inner);
            if !inner_comps.is_empty() {
                let text = inner_comps.iter().map(|t| serialize(t).trim().to_owned()).collect::<Vec<_>>().join(" ");
                pending = Some(format!("[{text}]"));
            }
        } else {
            if matches!(c.first(), Some(Token::Function(n)) if n.eq_ignore_ascii_case("repeat")) {
                return None;
            }
            if comp_ident(c).is_some_and(|w| w.eq_ignore_ascii_case("none")) {
                return None;
            }
            names_before.push(pending.take());
            let ser = crate::cssom_specified::ser_grid_track_item(c);
            tracks.push(ser);
        }
    }
    (!tracks.is_empty()).then_some((names_before, tracks, pending))
}

/// Rebuilds the `grid-template` shorthand from its 3 serialized longhand strings.
pub(crate) fn rebuild_grid_template(rows: &str, cols: &str, areas: &str) -> String {
    if areas == "none" {
        if rows == "none" && cols == "none" {
            return "none".to_owned();
        }
        return format!("{rows} / {cols}");
    }
    let area_toks = tokenize(areas);
    let area_rows: Vec<String> = split_components(&area_toks)
        .into_iter()
        .filter_map(|c| match c {
            [Token::String(s)] => Some(serialize(&[Token::String(s.clone())])),
            _ => None,
        })
        .collect();
    if area_rows.is_empty() {
        return String::new();
    }
    let Some((names_before, row_tracks, trailing)) = decompose_explicit_tracks(rows) else {
        return String::new();
    };
    if row_tracks.len() != area_rows.len() {
        return String::new();
    }
    if cols != "none" && decompose_explicit_tracks(cols).is_none() {
        return String::new();
    }
    let mut parts: Vec<String> = Vec::new();
    for (idx, area_str) in area_rows.iter().enumerate() {
        if let Some(ln) = &names_before[idx] {
            parts.push(ln.clone());
        }
        parts.push(area_str.clone());
        if row_tracks[idx] != "auto" {
            parts.push(row_tracks[idx].clone());
        }
    }
    if let Some(ln) = trailing {
        parts.push(ln);
    }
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

fn quoted(s: &str) -> String {
    serialize(&[Token::String(s.to_owned())])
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
    let (mut areas, mut tracks, mut dir): (Option<String>, Vec<&[Token]>, Vec<&[Token]>) = (None, Vec::new(), Vec::new());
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
            let strings: Vec<Vec<Token>> = area_cells(&s).into_iter().map(|c| vec![Token::String(c.to_owned())]).collect();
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
        let strings: Vec<String> = tokenize(areas)
            .into_iter()
            .filter_map(|t| if let Token::String(s) = t { Some(s) } else { None })
            .collect();
        let cells: Vec<Vec<&str>> = strings.iter().map(|s| area_cells(s)).collect();
        let joined = match cells.as_slice() {
            [one] if !row => one.join(" "),
            _ if row && cells.iter().all(|c| c.len() == 1) => cells.iter().map(|c| c[0]).collect::<Vec<_>>().join(" "),
            _ => return String::new(),
        };
        parts.push(quoted(&joined));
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
    let ok = if prop == "grid-template" {
        expand_grid_template(toks, &mut expanded)
    } else if prop == "grid-lanes" {
        expand_grid_lanes(toks, &mut expanded)
    } else {
        expand_grid(toks, &mut expanded)
    };
    if !ok {
        return None;
    }
    let ser_one = |id: PropId, v: &[Token]| -> String {
        let vt = trim(v);
        crate::cssom_specified::serialize_specified_property(id.name(), vt)
            .or_else(|| crate::calc_serialize::canonicalize_math_in_tokens(vt))
            .unwrap_or_else(|| serialize(vt))
            .trim()
            .to_owned()
    };
    if prop == "grid-template" && expanded.len() == 3 {
        let r = ser_one(expanded[0].0, &expanded[0].1);
        let c = ser_one(expanded[1].0, &expanded[1].1);
        let a = ser_one(expanded[2].0, &expanded[2].1);
        return Some(rebuild_grid_template(&r, &c, &a));
    }
    if prop == "grid-lanes" && expanded.len() == 4 {
        let v: Vec<String> = expanded.iter().map(|(id, v)| ser_one(*id, v)).collect();
        return Some(format_grid_lanes_shorthand(&v[0], &v[1], &v[2], &v[3]));
    }
    if prop == "grid" && expanded.len() == 6 {
        let r = ser_one(expanded[0].0, &expanded[0].1);
        let c = ser_one(expanded[1].0, &expanded[1].1);
        let a = ser_one(expanded[2].0, &expanded[2].1);
        let f = ser_one(expanded[3].0, &expanded[3].1);
        let ar = ser_one(expanded[4].0, &expanded[4].1);
        let ac = ser_one(expanded[5].0, &expanded[5].1);
        return Some(rebuild_grid(&r, &c, &a, &f, &ar, &ac));
    }
    None
}

#[cfg(test)]
mod tests {
    use crate::ua::tests::{read, El};
    use crate::{get_inline_property, parse_inline_style, StyleEngine};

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
