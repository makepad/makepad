//! `engine-requests` and `engine-reply` (relax_compiler::inspect::engine_req holds both streams).

use relax_compiler::inspect::engine_req::*;
use crate::{json_str, now_ms, Out, Req};

/// `engine-requests [after=<seq>]`: the requests kept, oldest first; `engine-reply` answers one.
pub(crate) fn cmd_requests(req: &Req, out: &mut Out) {
    let after = req.num("after", 0);
    let q = REQUESTS.lock().unwrap_or_else(|e| e.into_inner());
    let lines: Vec<String> = q.iter().filter(|r| r.seq > after).map(|r| r.json.clone()).collect();
    drop(q);
    out.line(&format!("{{\"engine_requests\":{},\"node\":{},\"now_ms\":{}}}", lines.len(), json_str(&node_name()), now_ms()));
    for l in lines {
        // a request is up to ~25 KB: never cut one off at the reply limit
        out.line(&l);
    }
}

/// `engine-reply id=<id> status=<status> message=<text>` (or the same as one JSON object).
pub(crate) fn cmd_reply(req: &Req, out: &mut Out) {
    let id = req.get("id").or(req.pos.first().map(String::as_str)).unwrap_or("");
    let status = req.get("status").or(req.pos.get(1).map(String::as_str)).unwrap_or("");
    let message = match req.get("message") {
        Some(m) => m.to_string(),
        None => req.pos.get(2..).map(|w| w.join(" ")).unwrap_or_default(),
    };
    match reply(id, status, &message) {
        Ok(seq) => out.line(&format!("{{\"replied\":{},\"status\":{},\"seq\":{seq}}}", json_str(id), json_str(status))),
        Err(e) => out.err(&e),
    }
}
