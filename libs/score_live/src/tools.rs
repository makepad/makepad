//! The Score tools every app's AI offers, run: their definitions are
//! `makepad-score-tools` (re-exported here), the ops and the guide text are
//! here. Stage's control API and Sandbox's chat both call these, so their
//! AIs see the same tool names, descriptions and guide text. What stays in each app is
//! its shell: Stage's open score, transport and library (`score_write`,
//! `score_play`, `score_save`, ...), Sandbox's per-game saves
//! (`world.score`).
//!
//! A tool's `source` is optional: without it an app with a score open
//! checks or hears that one ([`call`] takes it as `open`); an app without
//! one refuses.

use crate::listen::{self, Heard, Level};
use crate::model::{load_controlled, Diag, Loaded, LoadError};
use crate::palette::Features;
use crate::{theory, NoSamples};
use makepad_strict_json::{self as json, Value};

pub use makepad_score_tools::{find, ScoreToolDef, CHECK, GUIDE, INSTRUMENT_SEARCH, LISTEN, MORPH_PARAMS, PRESET_SEARCH, TOOLS};

/// The composer guide `score_guide` answers.
pub fn guide() -> String {
    crate::guide::overview()
}

/// Run Score tool `name` (dotted or underscored) with `args` (checked
/// against its schema by the registry). `open` is the app's open score, used when `args` has no
/// `source`. Blocking: `score_listen` renders, so a UI thread hands it to a
/// worker. `Err` is a refusal to show the model.
pub fn call(name: &str, args: &Value, open: Option<&str>, control: &crate::PrepareControl) -> Result<Value, String> {
    match find(name).map(|tool| tool.api_name) {
        Some("score_check") => check(&source_of(args, open)?, control).map_err(|e| e.to_string()),
        Some("score_listen") => listen_args(args, open, control).map(|(json, _)| json),
        _ => metadata_only(name, args),
    }
}

/// Answer a guide or catalogue query without reading or compiling a score.
pub fn metadata_only(name: &str, args: &Value) -> Result<Value, String> {
    match find(name).map(|tool| tool.api_name) {
        Some("score_guide") => match args.get("section").and_then(Value::as_str) {
            Some(name) => crate::guide::section(name).map(|text| json::obj(vec![("guide", json::s(text))])).ok_or_else(|| format!("the guide has no section `{name}`")),
            None => Ok(json::obj(vec![("guide", json::s(guide()))])),
        },
        Some("instrument_search") => Ok(instrument_search(args)),
        Some("morph_params") => Ok(morph_params(args)),
        Some("tandem_params") => Ok(tandem_params(args)),
        Some("tandem_patches") => Ok(tandem_patches(args)),
        Some("preset_search") => Ok(preset_search(args)),
        _ => Err(format!("no score tool `{name}`")),
    }
}

/// `score_listen`: its answer and what was heard (for a host that also
/// draws it), or its problems as the answer when the score does not load.
pub fn listen_args(args: &Value, open: Option<&str>, control: &crate::PrepareControl) -> Result<(Value, Option<Heard>), String> {
    let source = source_of(args, open)?;
    listen_args_after_load(args, &source, load_controlled(&source, control), control)
}

/// Finish a listen tool call with its load outcome, including a structured reply for an invalid score.
pub fn listen_args_after_load(args: &Value, source: &str, load: Result<Loaded, LoadError>, control: &crate::PrepareControl) -> Result<(Value, Option<Heard>), String> {
    match load.and_then(|loaded| hear_args(args, loaded, control)) {
        Ok((answer, heard)) => Ok((answer, Some(heard))),
        Err(error @ (LoadError::Unfinished { .. } | LoadError::Memory { .. })) => Err(error.to_string()),
        Err(LoadError::Cancelled) => Err("the listen was cancelled".into()),
        Err(LoadError::Problems(diags)) => Ok((json::obj(vec![("ok", Value::Bool(false)), ("problems", problems(&diags, source))]), None)),
    }
}

fn hear_args(args: &Value, loaded: Loaded, control: &crate::PrepareControl) -> Result<(Value, Heard), LoadError> {
    let doc = loaded.doc.clone();
    let int = |key: &str| match args.get(key) {
        Some(Value::Int(n)) => Some(*n as f64),
        Some(Value::F64(n)) => Some(*n),
        _ => None,
    };
    let from_bar = int("from_bar").unwrap_or(0.0).clamp(0.0, 10_000.0) as u32;
    let bars = int("bars").unwrap_or(4.0).clamp(1.0, 64.0) as u32;
    let params: Vec<(String, f32)> = match args.get("params") {
        Some(Value::Obj(pairs)) => pairs.iter().filter_map(|(k, v)| match v {
            Value::Int(n) => Some((k.clone(), *n as f32)),
            Value::F64(n) => Some((k.clone(), *n as f32)),
            _ => None,
        }).collect(),
        _ => Vec::new(),
    };
    // Fields held live from a bar on (a control moved mid-render): on the
    // one prepared graph, as the editor panel's knobs land.
    let bar_seconds = doc.beats_per_bar() * 60.0 / doc.clock.bpm.max(1.0);
    let held: Vec<crate::held::Held> = match args.get("held") {
        Some(Value::Arr(items)) => items.iter().filter_map(|item| {
            let (node, field) = crate::held::node_field(item.get("path")?.as_str()?)?;
            let number = |v: &Value| match v {
                Value::Int(n) => Some(*n as f64),
                Value::F64(n) => Some(*n),
                Value::Str(t) => t.trim().parse::<f64>().ok(),
                _ => None,
            };
            let value = number(item.get("value")?)? as f32;
            let at = item.get("at_bar").and_then(number).unwrap_or(0.0) * bar_seconds;
            Some(crate::held::Held { at, node: node.to_string(), field: field.to_string(), value })
        }).collect(),
        _ => Vec::new(),
    };
    // What each held field lands on (none: it is only heard once written).
    let landed: Vec<Value> = held.iter().map(|h| {
        let n = crate::held::targets(&doc, &h.node, &h.field).len();
        json::obj(vec![
            ("path", json::s(format!("{}.{}", h.node, h.field))),
            ("value", Value::F64(h.value as f64)),
            ("from_s", num(h.at)),
            ("lands", json::s(if n > 0 { format!("live on {n} loop(s) or control(s)") } else { "nowhere live: write it to hear it".to_string() })),
        ])
    }).collect();
    let mut heard = listen::listen_loaded(loaded, from_bar, bars, params, held, &NoSamples, control)?;
    heard.warnings.extend(doc.missing_library_patches().map(|(_, patch)| crate::tandem_library::missing_patch_message(patch)));
    let mut answer = heard_json(&heard);
    if let Value::Obj(fields) = &mut answer {
        fields.push(("held".into(), Value::Arr(landed)));
    }
    Ok((answer, heard))
}

/// `morph_params`: Morph's schema as the AI reads it (some groups or all).
pub fn morph_params(args: &Value) -> Value {
    use makepad_audio_synth::{kit::matrix, morph};
    let groups: Vec<String> = match args.get("groups") {
        Some(Value::Arr(items)) => items.iter().filter_map(|g| g.as_str().map(str::to_string)).collect(),
        _ => Vec::new(),
    };
    let schema = &morph::layout().schema;
    // Without groups: everything but the rack's effects (~30 groups; asked for by name, `fx_*` for all).
    let wanted: Vec<&str> = if groups.is_empty() {
        schema.groups.iter().map(|g| g.name.as_str()).filter(|g| !g.starts_with("fx_")).collect()
    } else {
        groups.iter().map(String::as_str).collect()
    };
    json::obj(vec![
        ("structure", json::s(morph::STRUCTURE.to_string())),
        ("params", json::s(schema.describe(&wanted))),
        ("mods", json::s(matrix::ABOUT.to_string())),
        ("presets", Value::Arr(morph::PRESETS.iter().map(|(n, about, _)| json::s(format!("{n}: {about}"))).collect())),
        ("groups", Value::Arr(schema.groups.iter().map(|g| json::s(g.name.clone())).collect())),
    ])
}

/// `tandem_params`: Tandem's schema as the AI reads it.
pub fn tandem_params(args: &Value) -> Value {
    use makepad_audio_synth::tandem::schema;
    let groups: Vec<String> = match args.get("groups") {
        Some(Value::Arr(items)) => items.iter().filter_map(|g| g.as_str().map(str::to_string)).collect(),
        _ => Vec::new(),
    };
    let int = |k: &str| match args.get(k) {
        Some(Value::Int(n)) => Some(*n),
        Some(Value::F64(n)) => Some(*n as i64),
        _ => None,
    };
    let s = schema::schema();
    let mut out = vec![("structure", json::s(schema::STRUCTURE.to_string())), ("types", json::s(schema::describe_types()))];
    if !groups.is_empty() {
        let wanted: Vec<&str> = groups.iter().map(String::as_str).collect();
        out.push(("params", json::s(s.describe(&wanted))));
    }
    if let Some(t) = int("osc_type") {
        out.push(("osc", json::s(schema::describe_osc(t.clamp(0, 11) as u8))));
    }
    if let Some(t) = int("fx_type") {
        out.push(("fx", json::s(schema::describe_fx(t.clamp(0, 31) as u8))));
    }
    out.push(("groups", Value::Arr(s.groups.iter().map(|g| json::s(g.name.clone())).collect())));
    json::obj(out)
}

/// `tandem_patches`: library patches by words, or the categories.
pub fn tandem_patches(args: &Value) -> Value {
    let cats = crate::tandem_library::categories();
    if cats.is_empty() {
        return json::obj(vec![("installed", Value::Bool(false)), ("note", json::s(format!("not installed: {}; Tandem{{patch}} parts play Tandem's plain starting sound", crate::tandem_library::NOT_INSTALLED)))]);
    }
    let query = args.get("query").and_then(Value::as_str).unwrap_or("").to_lowercase();
    let limit = match args.get("limit") {
        Some(Value::Int(n)) => (*n).clamp(1, 100) as usize,
        _ => 20,
    };
    if query.trim().is_empty() {
        let list = cats.iter().map(|c| json::s(format!("{}: {}", c.name, c.patches.len()))).collect();
        return json::obj(vec![("installed", Value::Bool(true)), ("categories", Value::Arr(list))]);
    }
    let words: Vec<&str> = query.split_whitespace().collect();
    let mut hits: Vec<(usize, String)> = Vec::new();
    for c in &cats {
        for p in &c.patches {
            let hay = format!("{} {}", c.name, p.name).to_lowercase();
            let score = words.iter().filter(|w| hay.contains(*w)).count();
            if score > 0 {
                hits.push((score, format!("{}/{}", c.name, p.name)));
            }
        }
    }
    hits.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let list = hits.into_iter().take(limit).map(|(_, n)| json::s(n)).collect();
    json::obj(vec![("installed", Value::Bool(true)), ("patches", Value::Arr(list))])
}

/// `preset_search`: the browser's preset index, searched as it searches.
pub fn preset_search(args: &Value) -> Value {
    let index = crate::browse::index_or_build();
    let text = |key: &str| args.get(key).and_then(Value::as_str).map(str::to_string);
    let limit = match args.get("limit") {
        Some(Value::Int(n)) => (*n).clamp(1, 40) as usize,
        Some(Value::F64(n)) => n.clamp(1.0, 40.0) as usize,
        _ => 12,
    };
    let facets = crate::browse::Facets { engine: text("engine"), category: text("category").map(|c| c.to_lowercase()), ..Default::default() };
    let found: Vec<usize> = match text("similar_to") {
        Some(like) => {
            let like = like.to_lowercase();
            let of = index.entries.iter().position(|e| e.choice.label.to_lowercase() == like || e.choice.fields.iter().any(|(_, v)| v.trim_start_matches('@').trim_matches('"').to_lowercase() == like.trim_start_matches('@')));
            match of {
                Some(of) => index.similar(of, limit * 4).into_iter().filter(|i| crate::browse::search_in(std::slice::from_ref(&index.entries[*i]), &text("query").unwrap_or_default(), &facets).len() == 1).collect(),
                None => Vec::new(),
            }
        }
        None => index.search(&text("query").unwrap_or_default(), &facets),
    };
    let entries: Vec<(usize, &crate::browse::Entry)> = found.iter().map(|i| (*i, &index.entries[*i])).collect();
    json::obj(vec![
        ("results", Value::Arr(crate::browse::describe(&entries, limit).into_iter().map(json::s).collect())),
        ("total", Value::Int(found.len() as i64)),
    ])
}

/// `instrument_search`: the palette's best matches for a description.
pub fn instrument_search(args: &Value) -> Value {
    let query = args.get("query").and_then(Value::as_str).unwrap_or("");
    let kind = args.get("kind").and_then(Value::as_str).filter(|k| *k != "any");
    let role = args.get("role").and_then(Value::as_str);
    let limit = match args.get("limit") {
        Some(Value::Int(n)) => (*n).clamp(1, 20) as usize,
        Some(Value::F64(n)) => n.clamp(1.0, 20.0) as usize,
        _ => 6,
    };
    let hits = crate::palette::search(query, kind, role, limit);
    let results = hits.iter().map(|hit| {
        let e = &hit.entry;
        let mut fields = vec![
            ("id", json::s(e.id.clone())),
            ("name", json::s(e.name.clone())),
            ("code", json::s(e.code())),
            ("family", json::s(e.family.clone())),
            ("roles", Value::Arr(e.roles.iter().map(|r| json::s(r.clone())).collect())),
            ("words", json::s(e.tags.iter().chain(&e.measured).map(|w| w.replace('_', " ")).collect::<Vec<_>>().join(", "))),
            ("matched", Value::Arr(hit.matched.iter().map(|m| json::s(m.clone())).collect())),
        ];
        if let Some(f) = e.features {
            fields.push(("measured", measured_json(f)));
            if let Some(gain) = crate::palette::balance_gain(e) {
                fields.push(("gain", num((gain * 100.0).round() as f64 / 100.0)));
            }
        }
        json::obj(fields)
    }).collect();
    json::obj(vec![("results", Value::Arr(results))])
}

/// The source a call names, else the open score; with its last newline
/// (a trailing number without one is dropped by the parser).
pub fn source_of(args: &Value, open: Option<&str>) -> Result<String, String> {
    let source = match (args.get("source").and_then(Value::as_str), open) {
        (Some(given), _) => given,
        (None, Some(open)) => open,
        (None, None) => return Err("give the score's `source` (no score is open here)".into()),
    };
    Ok(if source.ends_with('\n') { source.to_string() } else { format!("{source}\n") })
}

/// Problems as the tools answer them: line, column, message (with its
/// node) and the line's text, at most 20.
pub fn problems(diags: &[Diag], source: &str) -> Value {
    let lines: Vec<&str> = source.lines().collect();
    Value::Arr(diags.iter().take(20).map(|d| json::obj(vec![
        ("line", Value::Int(d.line as i64)),
        ("col", Value::Int(d.col as i64)),
        ("message", json::s(match &d.node { Some(n) => format!("{n}: {}", d.message), None => d.message.clone() })),
        ("text", json::s(lines.get(d.line.saturating_sub(1) as usize).map_or("", |l| l.trim()))),
    ])).collect())
}

fn shader_warnings(doc: &crate::model::ScoreDoc) -> Value {
    let warnings = doc.warnings().iter().map(|w| json::obj(vec![
        ("node", json::s(w.diag.node.as_deref().unwrap_or(""))),
        ("line", Value::Int(w.diag.line as i64)),
        ("col", Value::Int(w.diag.col as i64)),
        ("shader_start", Value::Int(w.start as i64)),
        ("shader_end", Value::Int(w.end as i64)),
        ("message", json::s(w.diag.message.clone())),
    ])).collect();
    Value::Arr(warnings)
}

/// Load `source` and run its loop code for 8 bars: the document's
/// problems, or the loops' runtime errors with what the score declares.
pub fn check_diags(source: &str, control: &crate::PrepareControl) -> Result<Vec<Diag>, crate::LoadError> {
    crate::drive(check_diags_async(source, control))
}

pub async fn check_diags_async(source: &str, control: &crate::PrepareControl) -> Result<Vec<Diag>, LoadError> {
    match crate::load(source, control).await {
        Err(LoadError::Problems(diags)) => Ok(diags),
        Err(cancelled) => Err(cancelled),
        Ok(loaded) => check_diags_loaded(loaded, control),
    }
}

/// Run the completed score's loops and return their diagnostics.
pub fn check_diags_loaded(loaded: Loaded, control: &crate::PrepareControl) -> Result<Vec<Diag>, LoadError> {
    check_loops(loaded, control).map(|(errors, _)| errors)
}

fn check_loops(loaded: Loaded, control: &crate::PrepareControl) -> Result<(Vec<Diag>, usize), LoadError> {
    if control.is_cancelled() { return Err(LoadError::Cancelled); }
    let bar = loaded.doc.beats_per_bar();
    let mut composer = crate::compose::Composer::new(loaded.into_evaluated());
    let mut events = Vec::new();
    composer.pump(bar * 8.0, &mut events);
    if control.is_cancelled() { return Err(LoadError::Cancelled); }
    Ok((composer.errors(), events.len()))
}

/// `score_check`'s answer.
pub fn check(source: &str, control: &crate::PrepareControl) -> Result<Value, crate::LoadError> {
    crate::drive(check_async(source, control))
}

pub async fn check_async(source: &str, control: &crate::PrepareControl) -> Result<Value, LoadError> {
    check_after_load(source, crate::load(source, control).await, control)
}

/// Finish a check tool call from the same load outcome a stepped caller receives.
pub fn check_after_load(source: &str, load: Result<Loaded, LoadError>, control: &crate::PrepareControl) -> Result<Value, LoadError> {
    match load {
        Ok(loaded) => check_loaded(loaded, control),
        Err(LoadError::Problems(diags)) => Ok(json::obj(vec![("ok", Value::Bool(false)), ("problems", problems(&diags, source)), ("warnings", Value::Arr(Vec::new()))])),
        Err(error) => Err(error),
    }
}

/// Check the loops, library patches and shader warnings of a completed load.
pub fn check_loaded(loaded: Loaded, control: &crate::PrepareControl) -> Result<Value, LoadError> {
    let doc = loaded.doc.clone();
    let (mut errors, notes) = check_loops(loaded, control)?;
    let source = &doc.source;
    // A patch of the opt-in library this machine lacks plays something else:
    // a problem with the score as written, though it loads and plays.
    for (inst, patch) in doc.missing_library_patches() {
        let line = source.lines().position(|l| l.contains(patch)).map_or(1, |i| i as u32 + 1);
        errors.push(Diag { line, col: 1, node: Some(inst.to_string()), message: crate::tandem_library::missing_patch_message(patch) });
    }
    let names = |list: Vec<String>| Value::Arr(list.into_iter().map(json::s).collect());
    if control.is_cancelled() { return Err(crate::LoadError::Cancelled); }
    Ok(json::obj(vec![
        ("ok", Value::Bool(errors.is_empty())),
        ("problems", problems(&errors, source)),
        ("warnings", shader_warnings(&doc)),
        ("label", json::s(doc.label.clone())),
        ("bpm", num(doc.clock.bpm)),
        ("params", names(doc.clock.params.iter().map(|(n, v)| format!("{n} = {v}")).collect())),
        ("sections", names(doc.sections.iter().map(|s| format!("{} ({} bars{})", s.name, s.bars, s.next.as_ref().map(|n| format!(", next {n}")).unwrap_or_default())).collect())),
        ("arrange", names(doc.arrange.clone())),
        ("stingers", names(doc.loops.iter().filter(|l| l.stinger.is_some()).map(|l| l.name.clone()).collect())),
        ("loops", names(doc.loops.iter().filter(|l| l.stinger.is_none()).map(|l| {
            let follow = l.follow.as_ref().map(|(p, a, b)| format!(" follows {p} {a}..{b}")).unwrap_or_default();
            format!("{}{follow}", l.name)
        }).collect())),
        ("notes_in_8_bars", Value::Int(notes as i64)),
    ]))
}

fn num(value: f64) -> Value {
    Value::F64((value * 1000.0).round() / 1000.0)
}

fn measured_json(f: Features) -> Value {
    json::obj(vec![
        ("centroid_hz", num(f.centroid.round() as f64)),
        ("attack_ms", num(f.attack_ms.round() as f64)),
        ("decay_ms", num(f.decay_ms.round() as f64)),
        ("low", num((f.low * 100.0).round() as f64 / 100.0)),
        ("mid", num((f.mid * 100.0).round() as f64 / 100.0)),
        ("high", num((f.high * 100.0).round() as f64 / 100.0)),
        ("lufs", num((f.lufs * 10.0).round() as f64 / 10.0)),
    ])
}

/// `score_listen`'s answer for what was heard.
pub fn heard_json(heard: &Heard) -> Value {
    let level = |l: &Level| {
        let mut fields = vec![("peak_db", num(l.peak_db as f64)), ("rms_db", num(l.rms_db as f64))];
        if let Some(f) = l.measured {
            fields.push(("measured", measured_json(f)));
        }
        json::obj(fields)
    };
    let texts = |list: &[String]| Value::Arr(list.iter().map(|t| json::s(t.clone())).collect());
    let mut fields = vec![
        ("ok", Value::Bool(true)),
        ("from_bar", Value::Int(heard.from_bar as i64)),
        ("bars", Value::Int(heard.bars as i64)),
        ("latency_frames", Value::Int(heard.latency as i64)),
        ("bpm", num(heard.bpm)),
        ("master", {
            let mut master = level(&heard.master);
            if let Value::Obj(fields) = &mut master {
                fields.push(("width_db".into(), num(heard.width_db as f64)));
            }
            master
        }),
        ("nodes", Value::Obj(heard.nodes.iter().map(|(n, l)| (n.clone(), level(l))).collect())),
        ("bands_db", Value::Obj(heard.bands.iter().map(|(hz, db)| (format!("{hz}"), num(*db as f64))).collect())),
        ("balance", texts(&heard.balance)),
        ("onsets_per_bar", texts(&heard.onsets)),
        ("notes", Value::Obj(heard.notes.iter().map(|(loop_name, notes)| {
            (loop_name.clone(), json::s(notes.iter().take(NOTES_SHOWN).map(|(beat, name, vel)| format!("{}:{name}@{vel}", makepad_edit_values::number::fmt_num(*beat, 2))).collect::<Vec<_>>().join(" ")))
        }).collect())),
        ("per_bar", Value::Arr(heard.per_bar.iter().zip(&heard.per_bar_width).map(|((rms, bright), width)| json::obj(vec![("rms_db", num(*rms as f64)), ("bright_hz", num(*bright as f64)), ("width_db", num(*width as f64))])).collect())),
        ("loop_mix", Value::Obj(heard.loop_mix.iter().map(|l| {
            let mut fields = vec![("vs_master_db", num(l.vs_master_db as f64))];
            if let Some(kick) = l.vs_kick_db {
                fields.push(("vs_kick_db", num(kick as f64)));
            }
            (l.name.clone(), json::obj(fields))
        }).collect())),
        ("limiting", json::obj(vec![("max_over_ceiling_db", num(heard.limit_db as f64)), ("share_over_3db", num(heard.limit_share as f64))])),
        ("warnings", texts(&heard.warnings)),
        ("plan_notes", texts(&heard.plan_notes)),
    ];
    if !heard.probes.is_empty() {
        fields.push(("probes", Value::Obj(heard.probes.iter().map(|(node, probes)| {
            let ranges = probes.iter().map(|(name, values)| {
                (name.clone(), Value::Arr(values.iter().map(|v| Value::F64(*v as f64)).collect()))
            }).collect();
            (node.clone(), Value::Obj(ranges))
        }).collect())));
    }
    // Did the tone move across the window (a filter sweep, a build)?
    let bright = || heard.per_bar.iter().map(|(_, b)| *b).filter(|b| *b > 0.0);
    if let (Some(first), Some(last)) = (bright().next(), bright().last()) {
        fields.push(("bright_move_hz", json::obj(vec![
            ("first", num(first as f64)), ("last", num(last as f64)), ("delta", num((last - first) as f64)),
            ("min", num(bright().fold(f32::MAX, f32::min) as f64)), ("max", num(bright().fold(0.0, f32::max) as f64)),
        ])));
    }
    if !heard.clashes.is_empty() {
        let bar = heard.beats_per_bar;
        fields.push(("clashes", json::obj(vec![
            ("total", Value::Int(heard.clashes.len() as i64)),
            ("truncated", Value::Bool(heard.clashes.len() > CLASHES_SHOWN)),
            ("events", Value::Arr(heard.clashes.iter().take(CLASHES_SHOWN).map(|c| json::obj(vec![
                ("bar", Value::Int((c.beat / bar).floor() as i64)),
                ("beat", num(c.beat.rem_euclid(bar))),
                ("loops", json::s(format!("{} / {}", c.loop_a, c.loop_b))),
                ("notes", json::s(format!("{} / {}", theory::note_name(c.note_a), theory::note_name(c.note_b)))),
            ])).collect())),
        ])));
    }
    let cut: Vec<(String, Value)> = heard.notes.iter().filter(|(_, notes)| notes.len() > NOTES_SHOWN)
        .map(|(name, notes)| (name.clone(), json::obj(vec![("shown", Value::Int(NOTES_SHOWN as i64)), ("total", Value::Int(notes.len() as i64))])))
        .collect();
    fields.push(("truncated", Value::Bool(!cut.is_empty())));
    if !cut.is_empty() {
        fields.push(("notes_truncated", Value::Obj(cut)));
    }
    json::obj(fields)
}

/// Notes per loop and clashes `heard_json` writes out; it says when there
/// were more.
const NOTES_SHOWN: usize = 64;
const CLASHES_SHOWN: usize = 32;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guide_check_and_listen_answer() {
        use crate::{load_begin, LoadStep};
        use std::time::Duration;

        let guide = call("score_guide", &Value::Obj(Vec::new()), None, &crate::PrepareControl::default()).unwrap();
        let text = guide.get("guide").and_then(Value::as_str).unwrap();
        assert!(text.starts_with("# Writing a score"));
        let source = crate::templates::template("techno").unwrap();
        let args = json::obj(vec![("source", json::s(source))]);
        let checked = call("score_check", &args, None, &crate::PrepareControl::default()).unwrap();
        assert_eq!(checked.get("ok").and_then(Value::as_bool), Some(true), "{}", checked.to_json());
        let entry = "fn voice() { var x = gate if note > 120 { for i in 0..1000000 { x = fract(x + 0.125) } } x }";
        let costly = format!("use mod.score.*\nlet clock = Clock{{}}\nlet lead = Shader{{code: {entry:?}}}\n\
            let pitches = [60 62 64].filter(fn(p) {{ return p != 62 }})\n\
            let line = Loop{{play: lead beats: 1 notes: pitches.map(fn(p) {{ return [0 p 0.5 1] }})}}\nScore{{clock lead line}}");
        let report = check(&costly, &crate::PrepareControl::default()).unwrap();
        assert_eq!(report.get("ok").and_then(Value::as_bool), Some(true), "{}", report.to_json());
        assert!(report.get("problems").unwrap().as_arr().unwrap().is_empty());
        let warnings = report.get("warnings").unwrap().as_arr().unwrap();
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].get("node").and_then(Value::as_str), Some("lead"));
        assert_eq!(warnings[0].get("line"), Some(&Value::Int(3)));
        assert_eq!(warnings[0].get("shader_start"), Some(&Value::Int(0)));
        assert_eq!(warnings[0].get("shader_end"), Some(&Value::Int(entry.len() as i64)));
        assert!(warnings[0].get("message").unwrap().as_str().unwrap().contains("reduce loop sizes"));
        assert!(check_diags(&costly, &crate::PrepareControl::default()).unwrap().is_empty(), "a warning permits writing the score");

        let word = crate::PrepareControl::default();
        let whole = load_controlled(&costly, &word).unwrap();
        let LoadStep::Pending(mut pending) = load_begin(&costly, &word, Duration::ZERO) else {
            panic!("the checked score must exercise resume");
        };
        let stepped = loop {
            match pending.step(Duration::ZERO) {
                LoadStep::Pending(next) => pending = next,
                LoadStep::Done(result) => break result.unwrap(),
            }
        };
        assert_eq!(stepped.doc, whole.doc, "slicing preserves the checked document");
        assert_eq!(stepped.doc.warnings(), whole.doc.warnings(), "slicing preserves the shader warning and its source range");
        let notes = stepped.doc.loops[0].notes.as_ref().unwrap();
        assert_eq!(notes.iter().map(|n| n.note).collect::<Vec<_>>(), [60.0, 64.0], "the checked loop has the filtered and mapped pitches");
        assert_eq!(check_loaded(stepped, &word).unwrap(), report, "the loaded tool answer matches score_check, including diagnostics");

        let LoadStep::Pending(mut pending) = load_begin("loop {}", &word, Duration::ZERO) else {
            panic!("the runaway score must yield its first slice");
        };
        for slice in 1..=20 {
            let LoadStep::Pending(next) = pending.step(Duration::ZERO) else {
                panic!("the runaway score must stay pending at slice {slice}");
            };
            pending = next;
        }
        word.cancel();
        assert!(matches!(pending.step(Duration::ZERO), LoadStep::Done(Err(LoadError::Cancelled))),
            "the first slice after cancellation ends the load without a document or problems");
        assert!(!word.script_running(), "cancelling the pending load releases the script registration");
        // The open score stands in for a missing source.
        let open = call("score_check", &Value::Obj(Vec::new()), Some(source), &crate::PrepareControl::default()).unwrap();
        assert_eq!(open.to_json(), checked.to_json());
        assert!(call("score_check", &Value::Obj(Vec::new()), None, &crate::PrepareControl::default()).is_err());
        let broken = call("score_check", &json::obj(vec![("source", json::s("use mod.score.*\nlet x = Synth{preset: \n"))]), None, &crate::PrepareControl::default()).unwrap();
        assert_eq!(broken.get("ok").and_then(Value::as_bool), Some(false));
        assert!(broken.get("problems").and_then(Value::as_arr).is_some_and(|p| !p.is_empty()));
        let heard = call("score_listen", &json::obj(vec![("source", json::s(source)), ("bars", Value::Int(1))]), None, &crate::PrepareControl::default()).unwrap();
        assert_eq!(heard.get("ok").and_then(Value::as_bool), Some(true), "{}", heard.to_json());
        assert_eq!(heard.get("latency_frames"), Some(&Value::Int(128)), "score_listen reports the master limiter's latency in frames");
        assert!(heard.get("master").is_some() && heard.get("bands_db").is_some());
        let stopped = crate::PrepareControl::default();
        stopped.cancel();
        assert_eq!(call("score_listen", &args, None, &stopped).unwrap_err(), "the listen was cancelled",
            "a stopped load ends the listen request");
    }
}
