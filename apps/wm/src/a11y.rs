//! Hosted process endpoints. The shell and domains stay in the local HAL mirror;
//! each process keeps its own IDs, snapshots and action completion stream.
use makepad_app_host::{a11y::RemoteUi, hub::InputPeer, ClientId};
use makepad_remote::{json_str, Out, Req};
use makepad_studio_protocol::AppToStudio;
use std::{collections::BTreeMap, sync::{mpsc::Sender, Mutex, OnceLock}};

#[derive(Clone)]
struct Child { name: String, ui: RemoteUi, sender: Sender<makepad_app_host::hub::WebSocketOut>, input_peer: InputPeer }
fn children() -> &'static Mutex<BTreeMap<ClientId, Child>> {
    static CHILDREN: OnceLock<Mutex<BTreeMap<ClientId, Child>>> = OnceLock::new();
    CHILDREN.get_or_init(Default::default)
}
pub fn connected(id: ClientId, name: &str, sender: Sender<makepad_app_host::hub::WebSocketOut>, input_peer: InputPeer) {
    disconnected(id);
    children().lock().unwrap().insert(id, Child { name: name.into(), ui: RemoteUi::default(), sender, input_peer });
}
pub fn disconnected(id: ClientId) {
    let old = children().lock().unwrap().remove(&id);
    if let Some(mut old) = old { old.ui.reset(); }
}
pub fn apply(id: ClientId, msg: &AppToStudio) -> bool {
    apply_to_child(msg, || children().lock().unwrap().get(&id).map(|c| c.ui.clone()))
}
fn apply_to_child(msg: &AppToStudio, child: impl FnOnce() -> Option<RemoteUi>) -> bool {
    if !matches!(msg, AppToStudio::A11yUpdate { .. } | AppToStudio::InputRefused { .. } | AppToStudio::A11yActionDone { .. } | AppToStudio::A11yTypeDone { .. } | AppToStudio::A11yReadDone { .. } | AppToStudio::A11yLookupDone { .. }) { return false; }
    if let Some(ui) = child() { ui.apply(msg); }
    true
}
pub fn flush() {
    let children: Vec<_> = children().lock().unwrap().values().map(|c| (c.ui.clone(), c.sender.clone(), c.input_peer.clone())).collect();
    for (ui, sender, peer) in children { InputPeer::send(Some(&peer), &sender, ui.drain()); }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_hal::a11y::remote::Backend;
    use makepad_widgets::makepad_platform::a11y_tree::{self as a11y, ActionRequest, ActionResult, Actions, NodeId};
    use std::time::Duration;

    #[test]
    fn wm_routes_a_hosted_refusal_to_the_child_endpoint() {
        let ui = RemoteUi::default();
        let request = ActionRequest { req: 0, node: NodeId::widget(1), action: Actions::PRESS, arg: Default::default() };
        let pending = ui.action(0, request, makepad_hal::input::MOD_INJECTED, Duration::ZERO);
        let messages = ui.drain();
        let [makepad_studio_protocol::StudioToApp::A11yAction { bytes, .. }] = messages.as_slice() else { panic!("missing action"); };
        let req = a11y::wire::decode_action(bytes).unwrap().req;
        assert_eq!(pending, Err(format!("action {req} timed out; inspect before retrying")));
        let child = || Some(ui.clone());
        assert!(apply_to_child(&AppToStudio::InputRefused { req, reason: "declined".into() }, child));
        assert!(apply_to_child(&AppToStudio::A11yActionDone { req, result: ActionResult::Handled as u8 }, child));
        assert_eq!(ui.wait_action(req, Duration::ZERO), Err("declined".into()));
    }
}
/// The WM's host route as the HAL calls it (a C entry: under `makepad run` this code is JIT-compiled
/// and the HAL's is rustc's).
#[cfg(not(target_arch = "wasm32"))]
pub extern "C" fn ui_router(req: *const u8, len: usize, ctx: *mut u8, write: makepad_hal::a11y::UiWrite) -> bool {
    unsafe { makepad_hal::a11y::serve_ui_route(dispatch, req, len, ctx, write) }
}
pub fn dispatch(req: &Req, out: &mut Out) -> bool {
    if req.get("machine").is_some() { return false; }
    let children: Vec<_> = children().lock().unwrap().iter().map(|(id,c)| (*id,c.clone())).collect();
    if let Some(app) = req.get("app") {
        if app == "shell" { return makepad_hal::a11y::dispatch_local(req, out); }
        let matches: Vec<_> = children.iter().filter(|(id,c)| id.to_string() == app || c.name == app).collect();
        match matches.as_slice() {
            [(_, child)] => { child.ui.dispatch(req, out); }
            [] => out.err("no such hosted app; ui lists connected apps (app=shell selects local sessions)"),
            _ => out.err("ambiguous app name; use app=CLIENT_ID from ui"),
        }
        return true;
    }
    // Window selectors and commands with state/action scope address the local tree by default.
    // A child is always selected explicitly before a mutation, so repeated IDs cannot collide.
    if req.get("w").is_some() || !matches!(req.pos.first().map_or("", String::as_str), "" | "find" | "lint" | "speak") { return false; }
    makepad_hal::a11y::dispatch_local(req, out);
    for (id, child) in children {
        if req.get("json") == Some("1") {
            out.line(&format!("{{\"app\":\"{id}\",\"name\":{}}}", json_str(&child.name)));
        } else { out.line(&format!("app={id} {}", json_str(&child.name))); }
        child.ui.dispatch(req, out);
    }
    true
}
