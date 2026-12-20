//! Semantic views of a checked program, and byte-span edits of its sources. The
//! index owns ids and item-relative sites, never references into a replaceable
//! compiler session.
// `ir_asm` alone calls the JIT's unsafe entry points.
#![deny(unsafe_code)]

mod edit;
mod file_view;
mod format;
mod index;
#[allow(unsafe_code)]
mod ir_asm;
mod query;
mod reach;
mod slice;
#[cfg(test)]
mod tests;

use crate::json::Json;
use crate::serve_rpc::{encode, quote};
pub use index::CodeViewIndex;
pub(crate) use ir_asm::{emit, lower};

pub const COMMANDS: &[&str] = &[
    "tree", "outline", "item", "slice", "callers", "callees", "path", "uses",
    "writers", "readers", "constructors", "matchers", "impls", "locks",
    "unsafe-surface", "hot-check", "invariants", "splash", "impact", "tests",
    "file", "effects", "patch", "rename", "affected", "ir", "asm",
];

struct Query<'a> {
    op: &'a str,
    target: &'a str,
    to: &'a str,
    kind: &'a str,
    depth: usize,
    budget: usize,
    json: bool,
}

impl<'a> Query<'a> {
    fn parse(method: &'a str, params: &'a Json) -> Result<Self, String> {
        let word = |key| params.get(key).map_or("", Json::str);
        let number = |name, default| match params.get(name) {
            None => Ok(default),
            Some(Json::Num(n)) if *n >= 0.0 && n.fract() == 0.0 && *n <= usize::MAX as f64 => Ok(*n as usize),
            _ => Err(format!("invalid {name}")),
        };
        let op = match method.strip_prefix("code.").unwrap_or(method) {
            "read" => "item",
            "query" => word("op"),
            op => op,
        };
        if !COMMANDS.contains(&op) { return Err(format!("unknown code command '{op}'")); }
        let target = if word("target").is_empty() { word("scope") } else { word("target") };
        if target.is_empty() && !matches!(op, "tree" | "invariants" | "effects" | "affected") { return Err(format!("{op} needs a target")); }
        let to = word("to");
        if op == "path" && to.is_empty() { return Err("path needs a destination".into()); }
        if op == "rename" && to.is_empty() { return Err("rename needs a new name".into()); }
        if op == "patch" && word("text").is_empty() { return Err("patch needs a replacement".into()); }
        let kind = word("kind");
        if !kind.is_empty() && (op != "uses" || !matches!(kind, "read" | "write" | "call" | "type" | "impl" | "construct" | "match")) {
            return Err("uses --kind expects read|write|call|type|impl|construct|match".into());
        }
        let depth = number("max_depth", number("depth", match op {
            "tree" => 2, "callers" | "callees" => 1, _ => usize::MAX,
        })?)?;
        let budget = number("budget_tokens", number("budget", 16384)?)?;
        let json = !matches!(params.get("json"), Some(Json::Bool(false)));
        if json && budget < 2 { return Err("JSON requires a budget of at least two".into()); }
        Ok(Self { op, target, to, kind, depth, budget, json })
    }
}

/// The result is a JSON value, either structured rows or a compact text string.
pub(crate) fn answer(session: &mut crate::serve::Session, method: &str, params: &Json) -> Result<String, String> {
    let query = Query::parse(method, params)?;
    session.reach_query_files()?;
    crate::syms::set_unit(&mut *session.unit);
    // Held outside the session while answering: rename asks it questions.
    let view = session.code_view.take().unwrap_or_else(|| {
        let mut crates = crate::check::workspace_crates(&session.unit.prog, session.root);
        for &k in &session.own_crates {
            if !crates.contains(&k) { crates.push(k); }
        }
        CodeViewIndex::new(&session.unit, &crates)
    });
    let (unit, root) = (&session.unit, session.root);
    let mut plan = None;
    let result = match query.op {
        "file" => view.file(&unit.prog, root, &query, params),
        "effects" => view.effects(unit, root, &query),
        "affected" => {
            let paths: Vec<_> = params.get("paths").map_or(&[][..], Json::arr).iter().map(Json::str).collect();
            Ok(view.affected(unit, root, &query, &paths))
        }
        "ir" | "asm" => view.compiled(session, &query, params),
        "patch" => view.patch(session, &query, params.get("text").map_or("", Json::str)).map(|p| { plan = Some(p); String::new() }),
        "rename" => view.rename(session, &query).map(|p| { plan = Some(p); String::new() }),
        _ => view.query(&unit.prog, root, &query),
    };
    session.code_view = Some(view);
    let mut result = result?;
    if let Some(plan) = plan {
        result = if matches!(params.get("apply"), Some(Json::Bool(true))) {
            edit::apply(session, plan)?.finish()
        } else { plan.out.finish() };
    }
    Ok(if query.json { result } else { quote(&result) })
}

fn schema_params(pkg: &str, method: &str, params: &Json) -> String {
    let path = format!("code:{{\"method\":{},\"params\":{}}}", quote(method), encode(params));
    format!("{{\"pkg\":{},\"path\":{}}}", quote(pkg), quote(&path))
}

/// Use a running server for this checkout, machine and profile. With no
/// server the identical handler owns one short-lived check session.
pub fn request(sess: &std::sync::Arc<crate::Session>, method: &str, mut params: Json) -> Result<String, String> {
    let query = Query::parse(method, &params)?;
    let package = crate::serve_rpc::string(&params, "pkg")?;
    if package.starts_with('-') { return Err("invalid package name".into()); }
    let dir = crate::serve_rpc::workspace(&std::env::current_dir().map_err(|e| e.to_string())?)
        .and_then(|root| crate::serve_rpc::directory(&root, crate::cfg::CfgSet::machine(sess, &[]).triple(), "dev"));
    let mut args = vec!["--json".to_string(), package.to_string()];
    if let Some(Json::Arr(flags)) = params.get("flags") {
        args.extend(flags.iter().map(|s| s.str().to_owned()));
    }
    if args.len() == 2 && matches!(query.op, "tests" | "affected" | "rename") { args.push("--tests".into()); }
    // Compiling needs a session no edit has touched: never the resident server's.
    let compiles = matches!(query.op, "ir" | "asm");
    if !compiles && args.len() == 2 && sess.options.check_target == crate::options::CheckTarget::Host {
        if let Ok(dir) = dir {
            if dir.join("endpoint").is_file() && crate::serve_rpc::request(&dir, "status", "{}")
                .is_ok_and(|s| s.get("compiler").map(Json::str) == Some(crate::jit::PROVENANCE)) {
                let value = crate::serve_rpc::request(&dir, "schema", &schema_params(package, method, &params))?;
                return Ok(if query.json { encode(&value) } else { value.str().into() });
            }
        }
    }
    crate::diag::enable();
    // Priming a reloadable session commits fresh file versions. Cache inspection
    // needs the original definitions whose identities a run records on disk.
    let kind = if compiles { crate::run::CheckSession::Inspect } else { crate::run::CheckSession::Reloadable };
    let mut session = crate::run::load_check_session_for(sess, &args, kind)?;
    session.check();
    let json = query.json;
    if let Json::Obj(fields) = &mut params {
        fields.retain(|(name, _)| name != "one_shot");
        if compiles { fields.push(("one_shot".into(), Json::Bool(true))); }
    }
    let result = session.code_query(method, &params)?;
    if json { Ok(result) } else { Ok(crate::json::parse(result.as_bytes())?.str().into()) }
}
