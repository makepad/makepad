//! Remote consumers run on their own threads. Native and hosted apps use the same grammar,
//! resolution, snapshots and answers; only transport and waiting differ.
use super::*;
use makepad_a11y::{query::Query, render, ActionArg, Actions, Node, NodeId, States};
use crate::input;
use makepad_remote_core::{json_str, Out, Req};

pub type Trees = Vec<(u64, Tree)>;
pub type Snapshots = Mutex<HashMap<String, Trees>>;

pub trait Backend {
    /// A command holds its snapshot consumer while it runs. The first hold that turns
    /// the builder on waits for every session's built frame, bounded by the command timeout.
    fn activate(&self, timeout: Duration);
    fn deactivate(&self);
    fn trees(&self) -> Trees;
    fn wait_change(&self, versions: &[(u64, u64)], timeout: Duration);
    /// Requests one lookup frame in every session/window covered by [`Backend::trees`],
    /// returning a nonzero backend sequence, or zero if this backend has no lookup path.
    /// Hosted children answer through their host's hub with `StudioToApp::A11yLookup`.
    fn lookup(&self, _query: &str) -> u32 { 0 }
    /// Waits on the consumer thread until every selected tree has answered `seq` (or a
    /// newer lookup), or the timeout passes. A closed tree no longer needs an answer.
    fn wait_lookup(&self, _seq: u32, _timeout: Duration) {}
    /// Injects `request` and waits up to `timeout` for its result. One the app has not taken by
    /// then fails with `action N timed out`, and stays pending: [`Backend::wait_action`] waits on.
    fn action(&self, window: u64, request: ActionRequest, flags: u32, timeout: Duration) -> Result<ActionResult, String>;
    /// Waits up to `timeout` for action `req`, left pending by a timed-out [`Backend::action`]:
    /// its result, or None while the app still has not taken it; an error for no such action.
    fn wait_action(&self, req: u64, timeout: Duration) -> Result<Option<ActionResult>, String>;
    fn present(&self, window: u64, timeout: Duration) -> Result<(), String>;
    /// Text input into the window's focus, posted: it reaches the app in order with what is
    /// asked after it (a `present` waits for its frame), and nothing waits for the app here.
    fn type_text(&self, window: u64, text: &str) -> Result<(), String>;
    /// Returns the window's refusal sequence and the reason for its most recent refusal.
    fn refusals(&self, _window: u64) -> (u64, String) { (0, String::new()) }
    fn user_seq(&self, window: u64) -> Result<u64, String>;
    /// Feeds a pointer event into the window's input queue, where the OS's arrive (`mods` marks
    /// it injected, so it is not taken for the person).
    fn pointer(&self, window: u64, event: PointerEvent, x: f64, y: f64, button: u32, mods: u32) -> Result<(), String>;
    /// Frames the window's session has presented so far.
    fn frames(&self, window: u64) -> u64;
    /// The OS adapter's self-check of `window` ([`super::OsSelfCheck`]): the process's own
    /// windows only (the HAL's adapter walks them in place).
    fn os_selfcheck(&self, window: u64, act: bool) -> Result<String, String>;
}

struct CommandHold<'a> {
    backend: &'a dyn Backend,
    held: bool,
}
impl<'a> CommandHold<'a> {
    fn new(backend: &'a dyn Backend, timeout: Duration) -> Self {
        let mut hold = Self { backend, held: false };
        hold.activate(timeout);
        hold
    }
    fn activate(&mut self, timeout: Duration) {
        if !self.held {
            self.backend.activate(timeout);
            self.held = true;
        }
    }
    fn deactivate(&mut self) {
        if self.held {
            self.held = false;
            self.backend.deactivate();
        }
    }
}
impl Drop for CommandHold<'_> {
    fn drop(&mut self) {
        self.deactivate();
    }
}

#[derive(Clone, Copy)]
pub enum PointerEvent {
    Move,
    Down,
    Up,
}

pub fn versions(trees: &Trees) -> Vec<(u64, u64)> {
    trees.iter().map(|(k, t)| (*k, t.updates)).collect()
}

fn selected(req: &Req, trees: Trees) -> Result<Trees, String> {
    let pick = req.get("w").map(|w| -> Result<(Option<u32>, u32), String> {
        if let Some((s, w)) = w.split_once(':') {
            Ok((Some(s.parse::<u32>().map_err(|_| "w wants SESSION:INDEX")?), w.parse::<u32>().map_err(|_| "w wants SESSION:INDEX")?))
        } else {
            Ok((None, w.parse::<u32>().map_err(|_| "w wants INDEX or SESSION:INDEX")?))
        }
    }).transpose()?;
    let mut trees: Trees = trees.into_iter().filter(|(k, _)| pick.is_none_or(|(s, w)| *k as u32 == w && s.is_none_or(|s| *k >> 32 == s as u64))).collect();
    trees.sort_by_key(|(key, _)| *key);
    Ok(trees)
}

fn query(req: &Req, verb: &str) -> Result<(Query, String), String> {
    let mut terms = req.get("q").unwrap_or("").to_string();
    if let Some(id) = req.get("node").filter(|_| !verb.is_empty()) {
        NodeId::parse_short(id).ok_or("invalid node id")?;
        terms.push_str(&format!(" id={id}"));
    }
    // Accept both q='role=button name="Save as"' and ui find role=button name='Save as'.
    for (k, v) in &req.kv {
        if matches!(k.as_str(), "role" | "class" | "path" | "state" | "states" | "text" | "text~" | "value" | "value~" | "name~" | "nth" | "id" | "actions") || k == "action" && verb != "act" || k == "name" && !matches!(verb, "act" | "snap") {
            terms.push_str(&format!(" {k}={}", makepad_a11y::query::quote(v)));
        }
    }
    if verb == "find" {
        for word in req.pos.iter().skip(1) {
            terms.push(' ');
            terms.push_str(&makepad_a11y::query::quote(word));
        }
    }
    Ok((Query::parse(&terms)?, terms))
}

pub fn find(trees: &Trees, q: &Query) -> Vec<(u64, Node)> {
    q.find_in(trees.iter().map(|(k, t)| (*k, t))).into_iter().map(|(k, n)| (k, n.clone())).collect()
}

/// The app builds its tree on request. Its first tree may take longer than `timeout_ms`,
/// so a caller can retry a query or action that received this answer.
pub const NO_TREE_YET: &str = "no tree yet (none built within timeout_ms; nothing was done)";

pub fn resolve(trees: &Trees, q: &Query) -> Result<(u64, Node), String> {
    let rows = find(trees, q);
    if rows.is_empty() && trees.iter().all(|(_, t)| t.nodes.is_empty()) { return Err(NO_TREE_YET.into()); }
    if rows.is_empty() { return Err("no such node (ui find lists matches)".into()); }
    if rows.len() != 1 { return Err(format!("ambiguous: {} nodes match; use nth=, node= or w=", rows.len())); }
    let (key, node) = rows.into_iter().next().unwrap();
    let tree = &trees.iter().find(|(k, _)| *k == key).unwrap().1;
    for id in tree.ancestors(node.id).into_iter().chain(std::iter::once(node.id)) {
        if let Some(n) = tree.node(id) {
            if n.states.contains(States::HIDDEN) { return Err(format!("node #{} is hidden", node.id.short())); }
            if n.states.contains(States::DISABLED) { return Err(format!("node #{} is disabled", node.id.short())); }
        }
    }
    Ok((key, node))
}

/// Readable JSON fields plus the canonical wire payload for lossless typed consumers. IDs are
/// strings (JavaScript numbers cannot represent all NodeIds); no second node decoder is needed.
pub fn tree_json(key: u64, tree: &Tree, nodes: Vec<Node>) -> String {
    let rows: Vec<_> = nodes.iter().map(|n| {
        let b = n.bounds;
        format!("{{\"id\":{},\"role\":{},\"name\":{},\"value\":{},\"text\":{},\"states\":{},\"actions\":{},\"toggle\":{},\"path\":{},\"class\":{},\"bounds\":[{},{},{},{}]}}",
            json_str(&n.id.short()), json_str(n.role.short()), json_str(&n.name), json_str(&n.value), json_str(n.text.as_ref().map_or("", |t| &t.content)), json_str(&n.states.list()), json_str(&n.actions.list()), json_str(n.toggle.short()), json_str(&n.path), json_str(&n.class), b.x, b.y, b.w, b.h)
    }).collect();
    let update = TreeUpdate { full: true, root: tree.root, focus: tree.focus, nodes, ..Default::default() };
    let mut bytes = Vec::new();
    makepad_a11y::wire::encode_update(&update, &mut bytes);
    let wire: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("{{\"window\":\"{}:{}\",\"root\":{},\"focus\":{},\"updates\":{},\"since\":{},\"nodes\":[{}],\"wire\":\"{}\"}}", key >> 32, key as u32, json_str(&tree.root.short()), json_str(&tree.focus.short()), tree.updates, tree.notify_seq, rows.join(","), wire)
}

fn rows_json(trees: &Trees, rows: &[(u64, Node)]) -> String {
    let entries: Vec<_> = trees.iter().map(|(k,t)| tree_json(*k, t, rows.iter().filter(|(w,_)| w == k).map(|(_, n)| n.clone()).collect())).collect();
    format!("\"trees\":[{}],\"count\":{}", entries.join(","), rows.len())
}
fn text_result(out: &mut Out, json: bool, field: &str, text: &str) {
    if json { out.line(&format!("{{{}:{}}}", json_str(field), json_str(text))); }
    else { for line in text.lines() { out.line(line); } }
}
fn number<T: std::str::FromStr>(req: &Req, key: &str, default: T) -> Result<T, String> {
    req.get(key).map(|v| v.parse().map_err(|_| format!("{key} wants a number"))).unwrap_or(Ok(default))
}
fn argument(req: &Req, action: Actions, node: &Node) -> Result<ActionArg, String> {
    let selection = node.text.as_ref().map_or((0, 0), |t| t.selection);
    Ok(match action {
        Actions::REPLACE_TEXT => ActionArg::Replace(number(req, "from", selection.0)?, number(req, "to", selection.1)?, req.get("t").ok_or("replace_text needs t=TEXT")?.into()),
        Actions::SET_TEXT_SELECTION => ActionArg::Range(number(req, "from", selection.0)?, number(req, "to", selection.1)?),
        Actions::SCROLL => ActionArg::Scroll(number(req, "dx", 0.0)?, number(req, "dy", 0.0)?),
        Actions::CUSTOM => ActionArg::Custom(req.get("name").ok_or("custom needs name=ACTION")?.into()),
        _ => match req.get("v") {
            Some(v) => v.parse::<f64>().ok().filter(|v| v.is_finite()).map(ActionArg::Number).unwrap_or_else(|| ActionArg::Text(v.into())),
            None => req.get("t").map(|v| ActionArg::Text(v.into())).unwrap_or_default(),
        }
    })
}

/// `ui act ... drag`: a pointer drag at a set rate on this consumer thread, one event at a time
/// on its due time whatever the app is doing, the way a mouse keeps reporting while the app
/// stalls. `legs` traversals of `dx,dy` (even: back at the start) over `ms`; the press is at
/// `x,y` from the node's top-left (default its centre). The answer gives the frames presented
/// meanwhile: the fewest in any 2 s window (`per_2s_min`, runs of 2 s or more) and the gaps.
fn paced_drag(req: &Req, backend: &dyn Backend, key: u64, node: &Node) -> Result<String, String> {
    let (dx, dy) = (number(req, "dx", 0.0f64)?, number(req, "dy", 0.0f64)?);
    if dx == 0.0 && dy == 0.0 { return Err("drag needs dx= and/or dy=".into()); }
    let (ms, hz) = (number(req, "ms", 1000.0f64)?, number(req, "hz", 120.0f64)?);
    if !(ms >= 1.0 && hz >= 1.0 && hz <= 8000.0) { return Err("drag wants ms>=1 and hz in 1..=8000".into()); }
    let legs = number(req, "legs", 1u32)?.max(1);
    let button = 1u32 << number(req, "b", 0u32)?.min(31);
    // positions come from the node's bounds: the app's layout points
    let mods = crate::automation::modifiers(&[req.get("mods").unwrap_or("").to_string()])? | input::MOD_INJECTED | input::MOD_LAYOUT_POINTS;
    let b = node.bounds;
    let x0 = b.x as f64 + number(req, "x", b.w as f64 * 0.5)?;
    let y0 = b.y as f64 + number(req, "y", b.h as f64 * 0.5)?;
    backend.pointer(key, PointerEvent::Move, x0, y0, 0, mods)?;
    backend.pointer(key, PointerEvent::Down, x0, y0, button, mods)?;
    let events = ((ms * hz / 1000.0).ceil() as u64).max(1);
    let start = Instant::now();
    let first_frames = backend.frames(key);
    let (mut seen, mut frame_ms) = (first_frames, Vec::new());
    let (mut sent, mut late_ms, mut end) = (0u64, 0.0f64, (x0, y0));
    while sent < events {
        let due = (sent + 1) as f64 * 1000.0 / hz;
        let now = start.elapsed().as_secs_f64() * 1000.0;
        let frames = backend.frames(key);
        frame_ms.extend((seen..frames).map(|_| now));
        seen = frames;
        if now < due {
            // short sleeps: the frame clock is read between events too
            std::thread::sleep(Duration::from_secs_f64(((due - now) / 1000.0).min(0.001)));
            continue;
        }
        late_ms = late_ms.max(now - due);
        sent += 1;
        let along = sent as f64 / events as f64 * legs as f64;
        let leg = along.floor() as u32;
        let part = if leg >= legs { if legs % 2 == 0 { 0.0 } else { 1.0 } } else if leg % 2 == 0 { along.fract() } else { 1.0 - along.fract() };
        end = (x0 + dx * part, y0 + dy * part);
        // a closed window ends the run with what it measured
        if backend.pointer(key, PointerEvent::Move, end.0, end.1, 0, mods).is_err() { break; }
    }
    let took = start.elapsed().as_secs_f64() * 1000.0;
    let _ = backend.pointer(key, PointerEvent::Up, end.0, end.1, button, mods);
    let mut gaps: Vec<f64> = frame_ms.windows(2).map(|w| w[1] - w[0]).collect();
    gaps.sort_by(f64::total_cmp);
    let pick = |q: f64| gaps.get(((gaps.len() as f64 * q) as usize).min(gaps.len().saturating_sub(1))).copied().unwrap_or(0.0);
    // the thinnest 2 s windows start right after a frame
    let in_2s = |t: f64| frame_ms.partition_point(|f| *f < t + 2000.0) - frame_ms.partition_point(|f| *f < t);
    let per_2s = std::iter::once(0.0).chain(frame_ms.iter().map(|f| f + 0.001)).filter(|t| t + 2000.0 <= took).map(in_2s).min();
    Ok(format!(
        "\"events\":{sent},\"ms\":{took:.0},\"late_ms_max\":{late_ms:.1},\"frames\":{},\"per_2s_min\":{},\"gap_ms\":{{\"median\":{:.1},\"p90\":{:.1},\"p99\":{:.1},\"max\":{:.1}}}",
        frame_ms.len(), per_2s.map_or("null".to_string(), |n| n.to_string()), pick(0.5), pick(0.9), pick(0.99), pick(1.0),
    ))
}

/// Shared command interpreter. All waits and action acknowledgements happen on its caller's
/// consumer thread, never in a widget draw or event handler.
pub fn dispatch(req: &Req, out: &mut Out, backend: &dyn Backend, snapshots: &Snapshots) {
    let verb = req.pos.first().map_or("", String::as_str);
    let Some(params) = makepad_remote_core::params::ui(verb) else {
        return out.err("ui: find, act, type, wait, done, present, snap, diff, speak, lint, oscheck (help lists arguments)");
    };
    if let Err(e) = req.validate_params(params) { return out.err(&e); }
    if let Err(e) = run(req, out, backend, snapshots) { out.err(&e); }
}
fn run(req: &Req, out: &mut Out, backend: &dyn Backend, snapshots: &Snapshots) -> Result<(), String> {
    let verb = req.pos.first().map_or("", String::as_str);
    let json = req.get("json") == Some("1");
    let timeout = Duration::from_millis(number(req, "timeout_ms", 5000u64)?);
    let mut hold = CommandHold::new(backend, timeout);
    let (q, terms) = query(req, verb)?;
    let start = Instant::now();
    let mut trees = selected(req, backend.trees())?;
    // (a window's present needs no tree: its window may be gone)
    let by_window = verb == "present" && q.is_empty();
    while !by_window && trees.iter().all(|(_, t)| t.nodes.is_empty()) && start.elapsed() < timeout && !out.cancelled() {
        backend.wait_change(&versions(&backend.trees()), timeout.saturating_sub(start.elapsed()).min(Duration::from_millis(100)));
        trees = selected(req, backend.trees())?;
    }
    if q.is_lookup() {
        let seq = backend.lookup(&terms);
        if seq != 0 { backend.wait_lookup(seq, timeout.saturating_sub(start.elapsed())); }
        trees = selected(req, backend.trees())?;
    }
    match verb {
        "" | "find" => {
            if (verb == "find" || json) && trees.iter().all(|(_, tree)| tree.nodes.is_empty()) {
                return Err(NO_TREE_YET.into());
            }
            let rows = find(&trees, &q);
            if json {
                let rows = if verb.is_empty() {
                    let start = req.get("node").map(|id| NodeId::parse_short(id).ok_or("invalid node id")).transpose()?;
                    let depth = req.get("depth").map(|_| number::<usize>(req, "depth", 0)).transpose()?;
                    rows.into_iter().filter(|(key, n)| {
                        let tree = &trees.iter().find(|(k, _)| k == key).unwrap().1;
                        let root = start.unwrap_or(tree.root);
                        if n.id == root { return true; }
                        let ancestors = tree.ancestors(n.id);
                        ancestors.iter().position(|id| *id == root).is_some_and(|d| depth.is_none_or(|max| ancestors.len() - d <= max))
                    }).collect()
                } else { rows };
                out.line(&format!("{{{}}}", rows_json(&trees, &rows)));
            }
            else if verb == "find" {
                for (key,n) in &rows {
                    let prefix = if trees.len() > 1 { format!("w={}:{} ", key >> 32, *key as u32) } else { String::new() };
                    out.line(&format!("{prefix}{}", render::node_line(n)));
                }
                out.line(&format!("-- {} matches", rows.len()));
            } else {
                let opt = render::TreeOptions { query: (!q.is_empty()).then_some(q), node: req.get("node").and_then(NodeId::parse_short), depth: req.get("depth").map(|_| number(req, "depth", 0)).transpose()?, max_lines: None };
                if trees.is_empty() { out.line("empty tree (nothing drawn yet)"); }
                for (key,tree) in &trees {
                    if trees.len() > 1 { out.line(&format!("window {}:{}", key >> 32, *key as u32)); }
                    for l in render::tree_text(tree, &opt).lines() { out.line(l); }
                }
            }
        }
        "act" | "type" => {
            if q.is_empty() { return Err("action needs node=ID or q=QUERY".into()); }
            let (key,node) = resolve(&trees, &q)?;
            let seq = backend.user_seq(key)?;
            if req.get("if_user_seq").is_some() && number(req, "if_user_seq", seq)? != seq { return Err("user_intervened: read activity and retry after inspecting the result".into()); }
            let before = backend.refusals(key).0;
            let check_refusal = || {
                let (after, reason) = backend.refusals(key);
                if after != 0 && after != before { Err(reason) } else { Ok(()) }
            };
            let invoke = |action, arg| -> Result<ActionResult, String> {
                if backend.user_seq(key)? != seq { return Err("user_intervened: sequence invalidated".into()); }
                let result = backend.action(key, ActionRequest { req: 0, node: node.id, action, arg }, input::MOD_INJECTED, timeout);
                check_refusal()?;
                let result = result?;
                if !matches!(result, ActionResult::Handled | ActionResult::Fallback) { return Err(format!("#{}: {}", node.id.short(), result.short())); }
                Ok(result)
            };
            // text input into the window's focus, for a node without replace_text (the code editor)
            let typed = |text: &str| -> Result<ActionResult, String> {
                if backend.user_seq(key)? != seq { return Err("user_intervened: sequence invalidated".into()); }
                backend.type_text(key, text)?;
                Ok(ActionResult::Fallback)
            };
            let action_name = req.pos.get(1).map(String::as_str).or(req.get("action"));
            if verb == "act" && action_name == Some("drag") {
                hold.deactivate();
                let measured = paced_drag(req, backend, key, &node);
                hold.activate(timeout);
                check_refusal()?;
                let measured = measured?;
                // Drain the last queued pointer event even if another consumer kept the tree active.
                let presented = backend.present(key, timeout);
                check_refusal()?;
                if presented.is_err() && backend.trees().iter().any(|(k, _)| *k == key) { presented?; }
                // the person's input during it invalidates the numbers, the way it does a sequence's
                if backend.user_seq(key)? != seq { return Err(format!("user_intervened: the drag ran, its numbers are not evidence: {{{measured}}}")); }
                let rows = find(&selected(req, backend.trees())?, &Query::parse(&format!("id={}", node.id.short()))?).into_iter().filter(|(k,_)| *k == key).collect::<Vec<_>>();
                if json { out.line(&format!("{{\"result\":\"dragged\",{measured}}}")); }
                else { out.line(&format!("dragged: {{{measured}}} {}", rows.first().map(|(_,n)| render::node_line(n)).unwrap_or_else(|| format!("#{} removed", node.id.short())))); }
                return Ok(());
            }
            let result = if verb == "type" {
                let text = req.get("t").ok_or("ui type needs t=TEXT")?;
                invoke(Actions::FOCUS, ActionArg::None)?;
                // Focus may move the caret; read its next semantic update before replacing.
                backend.present(key, timeout)?;
                if q.is_lookup() {
                    let seq = backend.lookup(&format!("id={}", node.id.short()));
                    if seq != 0 { backend.wait_lookup(seq, timeout); }
                }
                let fresh = selected(req, backend.trees())?;
                let (_, current) = resolve(&fresh, &Query::parse(&format!("id={}", node.id.short()))?)?;
                if current.actions.contains(Actions::REPLACE_TEXT) {
                    invoke(Actions::REPLACE_TEXT, argument(req, Actions::REPLACE_TEXT, &current)?)?
                } else {
                    typed(text)?
                }
            } else {
                let name = action_name.ok_or("ui act needs an action (press, focus, toggle, set_value, type, ...)")?;
                // `type`: `ui type`'s last step alone, into the focus an earlier `ui act ... focus` gave the node
                if name == "type" {
                    typed(req.get("t").ok_or("ui act type needs t=TEXT")?)?
                } else {
                    let action = Actions::from_short(name).ok_or_else(|| format!("unknown action `{name}`"))?;
                    invoke(action, argument(req, action, &node)?)?
                }
            };
            if req.get("wait") == Some("1") || verb == "type" || action_name == Some("type") {
                let presented = backend.present(key, timeout);
                check_refusal()?;
                presented?;
            }
            if backend.user_seq(key)? != seq { return Err("user_intervened: inspect before retrying an applied action".into()); }
            let after = selected(req, backend.trees())?;
            let rows = find(&after, &Query::parse(&format!("id={}", node.id.short()))?).into_iter().filter(|(k,_)| *k == key).collect::<Vec<_>>();
            if json { out.line(&format!("{{\"result\":{},{}}}", json_str(result.short()), rows_json(&after, &rows))); }
            else { out.line(&format!("{}: {}", result.short(), rows.first().map(|(_,n)| render::node_line(n)).unwrap_or_else(|| format!("#{} removed", node.id.short())))); }
        }
        "wait" => {
            let initial = find(&trees, &q);
            let expected = req.get("count").map(|_| number::<usize>(req, "count", 0)).transpose()?;
            loop {
                let rows = find(&trees, &q);
                let ok = if req.get("gone") == Some("1") { rows.is_empty() }
                    else if req.get("changed") == Some("1") { rows != initial }
                    else if let Some(n) = expected { rows.len() == n } else { !rows.is_empty() };
                if ok {
                    if json { out.line(&format!("{{\"elapsed_ms\":{},{}}}", start.elapsed().as_millis(), rows_json(&trees, &rows))); }
                    else {
                        for (_, n) in &rows { out.line(&render::node_line(n)); }
                        out.line(&format!("-- {} matches, {} ms", rows.len(), start.elapsed().as_millis()));
                    }
                    break;
                }
                if out.cancelled() { break; }
                let left = timeout.saturating_sub(start.elapsed());
                if left.is_zero() { return Err(format!("ui wait timed out after {} ms ({} matches)", start.elapsed().as_millis(), rows.len())); }
                if q.is_lookup() {
                    // Ask again once a frame changed a tree, or after the ordinary wait's 100 ms,
                    // so an idle app is not redrawn back to back for the whole wait.
                    backend.wait_change(&versions(&backend.trees()), left.min(Duration::from_millis(100)));
                    let seq = backend.lookup(&terms);
                    if seq != 0 { backend.wait_lookup(seq, timeout.saturating_sub(start.elapsed())); }
                } else {
                    // Use all versions, including windows excluded by w=, to avoid a missed wake.
                    let all = backend.trees();
                    let current = selected(req, all.clone())?;
                    if versions(&trees) != versions(&current) { trees = current; continue; }
                    backend.wait_change(&versions(&all), left.min(Duration::from_millis(100)));
                }
                trees = selected(req, backend.trees())?;
            }
        }
        // An action an `act` left waiting (its answer named `action N timed out`): its result once
        // the app has taken it, or that answer again. The caller waits with looks of its own, and
        // decides from the app's progress whether to wait on (makepad_test's waits).
        "done" => {
            let id = number::<u64>(req, "req", 0)?;
            if id == 0 { return Err("ui done needs req=N, the number an `act` that timed out named".into()); }
            let Some(result) = backend.wait_action(id, timeout)? else { return Err(format!("action {id} timed out; inspect before retrying")) };
            if !matches!(result, ActionResult::Handled | ActionResult::Fallback) { return Err(format!("action {id}: {}", result.short())); }
            if json { out.line(&format!("{{\"result\":{}}}", json_str(result.short()))); } else { out.line(result.short()); }
        }
        // The next present of the window a node is in: what `act wait=1` waits for, alone.
        "present" => {
            // A window alone (w=): what an act waits for after it, its node possibly gone (a press
            // that closes its own button's dialog); a window gone has no present to wait for.
            let key = if by_window {
                if req.get("w").is_none() { return Err("ui present needs node=ID, q=QUERY or w=WINDOW".into()); }
                trees.first().map(|(key, _)| *key)
            } else {
                Some(resolve(&trees, &q)?.0)
            };
            match key {
                Some(key) => {
                    backend.present(key, timeout)?;
                    if json { out.line("{\"presented\":true}"); } else { out.line("presented"); }
                }
                None => if json { out.line("{\"presented\":false,\"gone\":true}"); } else { out.line("window gone: no present to wait for"); },
            }
        }
        "snap" => {
            let name = req.get("name").ok_or("ui snap needs name=NAME")?;
            let count: usize = trees.iter().map(|(_,t)| t.nodes.len()).sum();
            lock(snapshots).insert(name.to_string(), trees);
            if json { out.line(&format!("{{\"snapshot\":{},\"count\":{count}}}", json_str(name))); }
            else { out.line(&format!("snapshot {name}: {count} nodes")); }
        }
        "diff" => {
            let a = req.get("a").ok_or("ui diff needs a=SNAPSHOT")?;
            let b = req.get("b").unwrap_or("now");
            let (a, b) = {
                let saved = lock(snapshots);
                (saved.get(a).cloned().ok_or_else(|| format!("no snapshot `{a}`"))?, if b == "now" { trees } else { saved.get(b).cloned().ok_or_else(|| format!("no snapshot `{b}`"))? })
            };
            let mut keys: Vec<_> = a.iter().chain(&b).map(|(k,_)| *k).collect(); keys.sort(); keys.dedup();
            let empty = Tree::default();
            let mut text = String::new();
            for k in keys {
                text.push_str(&format!("window {}:{}\n", k >> 32, k as u32));
                text.push_str(&render::diff_text(a.iter().find(|(key,_)| *key == k).map_or(&empty, |(_,t)| t), b.iter().find(|(key,_)| *key == k).map_or(&empty, |(_,t)| t)));
            }
            text_result(out, json, "diff", &text);
        }
        "speak" | "lint" => {
            let mut text = String::new();
            for (_, tree) in &trees {
                if verb == "lint" { text.push_str(&render::lint_text(tree)); }
                else if req.get("node").is_some() {
                    for n in q.find(tree) { text.push_str(&render::speak_node(tree, n)); text.push('\n'); }
                } else { text.push_str(&render::speak_since(tree, number(req, "since", 0)?)); }
            }
            text_result(out, json, verb, &text);
        }
        "oscheck" => {
            let key = trees.first().ok_or("no window with a tree")?.0;
            let text = backend.os_selfcheck(key, req.get("act") == Some("1"))?;
            text_result(out, json, "oscheck", &text);
        }
        _ => return Err("ui: find, act, type, wait, done, present, snap, diff, speak, lint, oscheck (help lists arguments)".into()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeBackend<'a> {
        trees: Trees,
        action: &'a dyn Fn(u64, ActionRequest, u32) -> ActionResult,
    }

    impl Backend for FakeBackend<'_> {
        fn activate(&self, _: Duration) {}
        fn deactivate(&self) {}
        fn trees(&self) -> Trees { self.trees.clone() }
        fn wait_change(&self, _: &[(u64, u64)], _: Duration) { unreachable!() }
        fn action(&self, key: u64, request: ActionRequest, flags: u32, _: Duration) -> Result<ActionResult, String> { Ok((self.action)(key, request, flags)) }
        fn wait_action(&self, _: u64, _: Duration) -> Result<Option<ActionResult>, String> { unreachable!() }
        fn present(&self, _: u64, _: Duration) -> Result<(), String> { unreachable!() }
        fn type_text(&self, _: u64, _: &str) -> Result<(), String> { unreachable!() }
        fn refusals(&self, key: u64) -> (u64, String) { Native.refusals(key) }
        fn user_seq(&self, _: u64) -> Result<u64, String> { Ok(0) }
        fn pointer(&self, _: u64, _: PointerEvent, _: f64, _: f64, _: u32, _: u32) -> Result<(), String> { unreachable!() }
        fn frames(&self, _: u64) -> u64 { unreachable!() }
        fn os_selfcheck(&self, _: u64, _: bool) -> Result<String, String> { unreachable!() }
    }

    #[test]
    fn find_before_the_first_tree_is_not_yet() {
        let snapshots = Snapshots::default();
        let ask = |backend: &dyn Backend, line: &str| -> Result<String, String> {
            let mut bytes = Vec::new();
            run(&Req::parse(line), &mut Out::new(&mut bytes), backend, &snapshots)?;
            Ok(String::from_utf8(bytes).unwrap())
        };
        let native = &super::super::Native;
        for line in [
            "ui find w=4294967295 timeout_ms=0",
            "ui find w=4294967295 timeout_ms=0 json=1",
            "ui w=4294967295 timeout_ms=0 json=1",
        ] {
            assert_eq!(ask(native, line).unwrap_err(), NO_TREE_YET, "{line}");
        }
        let dump = ask(native, "ui w=4294967295 timeout_ms=0").unwrap();
        assert_eq!(dump.trim(), "empty tree (nothing drawn yet)");

        let mut tree = Tree::new();
        let node = Node { id: NodeId(1), name: "Save".into(), ..Default::default() };
        tree.apply(TreeUpdate { full: true, root: node.id, nodes: vec![node], ..Default::default() });
        let backend = FakeBackend { trees: vec![(0, tree)], action: &|_, _, _| unreachable!() };
        let found = ask(&backend, "ui find name=Save timeout_ms=0").unwrap();
        assert!(found.contains("Save") && found.contains("-- 1 matches"), "{found}");
        let missing = ask(&backend, "ui find name=Open timeout_ms=0").unwrap();
        assert_eq!(missing.trim(), "-- 0 matches");
    }

    #[test]
    fn act_reports_the_refusal_before_its_done() {
        use crate::{backend_id, window_kind, CmdWriter, Id, OpenReq};
        use std::cell::Cell;

        let hal = Hal::new();
        let sid = hal.open(&OpenReq { backend: backend_id::HEADLESS, ..Default::default() }).session;
        let window = Id::new(1, 1);
        let key = window_key(sid, window.index);
        let mut writer = CmdWriter::new(sid);
        writer.window_create(window, window_kind::NORMAL, Id::NONE, [0., 0., 100., 100.], false);
        hal.submit(&writer.buf());
        let node = Node { id: NodeId(1), actions: Actions::PRESS, ..Default::default() };
        let mut tree = Tree::new();
        tree.apply(TreeUpdate { full: true, root: node.id, nodes: vec![node], ..Default::default() });
        let refuse = Cell::new(true);
        let reason = "the app refused the press";
        let action = |target, request, flags| {
            assert_eq!(target, key);
            let req = inject_action_in(&hal, key, request, flags);
            let mut writer = CmdWriter::new(sid);
            if refuse.get() { writer.input_refused(window, reason.as_bytes()); }
            writer.a11y_action_done(req, ActionResult::Handled as u32);
            hal.submit(&writer.buf());
            ActionResult::from_u8(wait_done(req, Duration::ZERO).unwrap())
        };
        let backend = FakeBackend { trees: vec![(key, tree)], action: &action };
        let press = || {
            let mut bytes = Vec::new();
            run(&Req::parse("ui act node=1 press"), &mut Out::new(&mut bytes), &backend, &Snapshots::default())?;
            Ok(String::from_utf8(bytes).unwrap())
        };
        let denied = press();
        refuse.set(false);
        let allowed = press();
        hal.close(sid);
        assert_eq!(denied, Err(reason.to_string()), "the refusal precedes the completion");
        assert!(allowed.unwrap().contains("handled"), "a later press can succeed");
    }

    #[test]
    fn ui_rejects_unknown_parameters() {
        let snapshots = Snapshots::default();
        let run = |line: &str| {
            let mut bytes = Vec::new();
            dispatch(&Req::parse(line), &mut Out::new(&mut bytes), &super::super::Native, &snapshots);
            String::from_utf8(bytes).unwrap()
        };
        let error = run("ui wait timeout=1");
        assert!(error.contains("unknown parameter \\\"timeout\\\""), "{error}");
        assert!(error.contains("timeout_ms"), "{error}");
        // No tree or window is needed: a zero-count condition is already satisfied.
        let ok = run("ui wait w=4294967295 count=0 timeout_ms=0 json=1");
        assert!(!ok.contains("\"err\""), "{ok}");
        assert!(ok.contains("\"count\":0"), "{ok}");
        let timed_out = run("ui wait w=4294967295 count=1 timeout_ms=0");
        assert!(timed_out.contains("ui wait timed out"), "{timed_out}");
        // An act over windows with no tree yet says so, not that the node is missing: the
        // tree may still come, and nothing was done, so the act may be sent again.
        let early = run("ui act press q=path=button w=4294967295 timeout_ms=0");
        assert!(early.contains(NO_TREE_YET) && !early.contains("no such node"), "{early}");
        // An act's present by its window: a window gone (its button closed it) has none to wait
        // for, at once; without a node or a window there is nothing to present.
        let gone = run("ui present w=4294967295 json=1");
        assert!(gone.contains("\"gone\":true") && !gone.contains("\"err\""), "{gone}");
        let error = run("ui present json=1");
        assert!(error.contains("needs node=ID, q=QUERY or w=WINDOW"), "{error}");
        // A key valid for one verb must not leak into the others.
        for line in ["ui find depth=1", "ui snap q=button", "ui lint node=1", "ui wait wait=1"] {
            let error = run(line);
            assert!(error.contains("unknown parameter"), "{line}: {error}");
        }
        // JSON requests use the identical validation, including query shorthand omitted by
        // the old all-verbs schema.
        let ok = run(r#"{"cmd":"ui wait","w":"4294967295","count":0,"timeout_ms":0,"states":"hidden","name~":"missing","actions":"press"}"#);
        assert!(!ok.contains("\"err\""), "{ok}");
    }
}
