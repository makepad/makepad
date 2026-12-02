//! The native WM shell's studio semantic transport. It exports the HAL mirror and
//! uses the same action/presentation backend as a local remote consumer.
use super::{Hub, Key};
use crate::a11y::{self, remote::Backend};
use makepad_a11y::{consumer, TreeUpdate};
use makepad_studio_protocol::{AppToStudio, StudioToApp};
use std::{collections::{HashMap, VecDeque}, sync::{Arc, Mutex, OnceLock, atomic::{AtomicBool, Ordering}, mpsc::{sync_channel, SyncSender, TrySendError}}, time::Duration};

enum Work {
    Request(StudioToApp),
    Update(u64, u64, Vec<u8>),
    Window(usize, Option<Key>),
    Hub(Arc<Hub>),
    Detached,
    Stop,
}
struct Queue { tx: SyncSender<Work>, overflow: VecDeque<Work> }
struct Bridge { queue: Mutex<Queue>, active: AtomicBool }
static BRIDGE: OnceLock<Bridge> = OnceLock::new();
fn post(work: Work) {
    let Some(bridge) = BRIDGE.get() else { return; };
    let mut queue = bridge.queue.lock().unwrap();
    if !queue.overflow.is_empty() { queue.overflow.push_back(work); }
    else if let Err(TrySendError::Full(work)) = queue.tx.try_send(work) {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| eprintln!("[hal-wm] semantic channel full; retaining queued work"));
        queue.overflow.push_back(work);
    }
}
pub(super) fn start(hub: Arc<Hub>) {
    BRIDGE.get_or_init(|| {
        let (tx, rx) = sync_channel(1);
        std::thread::Builder::new().name("wm-semantics".into()).spawn(move || {
            let mut hub: Option<Arc<Hub>> = None;
            let mut windows = HashMap::<usize, u64>::new();
            let mut versions = HashMap::<u64, u64>::new();
            let mut active = false;
            while let Ok(first) = rx.recv() {
                let mut work = VecDeque::from([first]);
                if let Some(bridge) = BRIDGE.get() { work.append(&mut std::mem::take(&mut bridge.queue.lock().unwrap().overflow)); }
                for work in work {
                    match work {
                        Work::Stop => { a11y::request_consumer(consumer::HOST, false); return; }
                        Work::Detached => {
                            hub = None; active = false; versions.clear();
                            a11y::request_consumer(consumer::HOST, false);
                        }
                        Work::Hub(new) => {
                            hub = Some(new); active = false; versions.clear();
                            a11y::request_consumer(consumer::HOST, false);
                        }
                        Work::Window(window, key) => {
                            if let Some(key) = key {
                                windows.insert(window, a11y::window_key(key.0, key.1.index));
                                if active { snapshot(&hub, &windows, &mut versions); }
                            }
                            else if let Some(key) = windows.remove(&window) {
                                versions.remove(&key);
                                if active {
                                    let mut bytes = Vec::new();
                                    makepad_a11y::wire::encode_update(&TreeUpdate { full: true, ..Default::default() }, &mut bytes);
                                    if let Some(hub) = &hub { hub.send(vec![AppToStudio::A11yUpdate { window, bytes }]); }
                                }
                            }
                        }
                        Work::Update(key, version, bytes) => {
                            if !active || versions.get(&key).is_some_and(|seen| *seen >= version) { continue; }
                            if let Some((&window, _)) = windows.iter().find(|(_, k)| **k == key) {
                                versions.insert(key, version);
                                if let Some(hub) = &hub { hub.send(vec![AppToStudio::A11yUpdate { window, bytes }]); }
                            }
                        }
                        Work::Request(StudioToApp::A11yState { consumers }) => {
                            active = consumers != 0;
                            if let Some(bridge) = BRIDGE.get() { bridge.active.store(active, Ordering::Release); }
                            a11y::request_consumer(consumer::HOST, active);
                            versions.clear();
                            // An OS consumer may already have a complete tree. Send it before
                            // deltas, skipping queued versions already covered by this snapshot.
                            if active {
                                snapshot(&hub, &windows, &mut versions);
                            }
                        }
                        Work::Request(StudioToApp::A11yAction { bytes, flags }) => {
                            if let Ok(action) = makepad_a11y::wire::decode_action(&bytes) {
                                let req = action.req;
                                let key = windows.values().copied().find(|k| a11y::with_tree(*k, |t| t.node(action.node).is_some()) == Some(true));
                                let (result, refused) = if let Some(key) = key {
                                    let before = a11y::Native.refusals(key).0;
                                    let result = a11y::Native.action(key, action, flags, Duration::from_secs(5)).unwrap_or(makepad_a11y::ActionResult::NoSuchNode);
                                    let (after, reason) = a11y::Native.refusals(key);
                                    (result, (after != 0 && after != before).then_some(reason))
                                } else {
                                    (makepad_a11y::ActionResult::NoSuchNode, None)
                                };
                                if let Some(hub) = &hub { hub.send(action_replies(req, result as u8, refused, hub.version)); }
                            }
                        }
                        Work::Request(StudioToApp::A11yRead { req, window, present }) => {
                            if let Some(&key) = windows.get(&window) {
                                let presented = !present || a11y::Native.present(key, Duration::from_secs(5)).is_ok();
                                if presented {
                                    if present { snapshot(&hub, &windows, &mut versions); }
                                    if let Ok(user_seq) = a11y::Native.user_seq(key) {
                                        if let Some(hub) = &hub { hub.send(vec![AppToStudio::A11yReadDone { req, user_seq }]); }
                                    }
                                }
                            }
                        }
                        Work::Request(StudioToApp::A11yLookup { req, query }) => {
                            // The worker is busy for up to one frame; queued updates are covered
                            // by this snapshot, and `versions` skips them afterwards.
                            let seq = a11y::Native.lookup(&query);
                            if seq != 0 { a11y::Native.wait_lookup(seq, Duration::from_secs(5)); }
                            snapshot(&hub, &windows, &mut versions);
                            if let Some(hub) = &hub { hub.send(vec![AppToStudio::A11yLookupDone { req }]); }
                        }
                        Work::Request(StudioToApp::A11yType { req, text }) => {
                            let Some(hub) = &hub else { continue; };
                            if hub.version < makepad_studio_protocol::A11Y_TYPE_DONE_VERSION { continue; }
                            let Some((_, &key)) = windows.iter().min_by_key(|(window,_)| *window) else { continue; };
                            let before = a11y::Native.refusals(key).0;
                            if a11y::Native.type_text(key, &text).is_ok() && a11y::Native.present(key, Duration::from_secs(5)).is_ok() {
                                let (after, reason) = a11y::Native.refusals(key);
                                let refused = (after != 0 && after != before).then_some(reason);
                                hub.send(type_replies(req, refused, hub.version));
                            }
                        }
                        Work::Request(_) => (),
                    }
                }
            }
        }).expect("WM semantic worker");
        Bridge { queue: Mutex::new(Queue { tx, overflow: VecDeque::new() }), active: AtomicBool::new(false) }
    });
    if let Some(bridge) = BRIDGE.get() { bridge.active.store(false, Ordering::Release); }
    post(Work::Hub(hub));
}
pub(super) fn request(message: &StudioToApp) -> bool {
    if !matches!(message, StudioToApp::A11yState { .. } | StudioToApp::A11yAction { .. } | StudioToApp::A11yRead { .. } | StudioToApp::A11yType { .. } | StudioToApp::A11yLookup { .. }) { return false; }
    post(Work::Request(message.clone())); true
}
pub(super) fn window(window: usize, key: Option<Key>) { post(Work::Window(window, key)); }
pub(super) fn detached() {
    if let Some(bridge) = BRIDGE.get() { bridge.active.store(false, Ordering::Release); }
    post(Work::Detached);
}
pub(super) fn stop() {
    if let Some(bridge) = BRIDGE.get() { bridge.active.store(false, Ordering::Release); }
    post(Work::Stop);
}
pub(crate) fn update(key: u64, bytes: &[u8]) {
    if BRIDGE.get().is_some_and(|b| b.active.load(Ordering::Acquire)) {
        let version = a11y::with_tree(key, |tree| tree.updates).unwrap_or(0);
        post(Work::Update(key, version, bytes.to_vec()));
    }
}

fn action_replies(req: u64, result: u8, refused: Option<String>, version: u32) -> Vec<AppToStudio> {
    input_replies(req, AppToStudio::A11yActionDone { req, result }, refused, version)
}

fn type_replies(req: u64, refused: Option<String>, version: u32) -> Vec<AppToStudio> {
    input_replies(req, AppToStudio::A11yTypeDone { req }, refused, version)
}

fn input_replies(req: u64, done: AppToStudio, refused: Option<String>, version: u32) -> Vec<AppToStudio> {
    match refused {
        Some(reason) if version >= makepad_studio_protocol::INPUT_REFUSED_VERSION => vec![AppToStudio::InputRefused { req, reason }, done],
        _ => vec![done],
    }
}

fn snapshot(hub: &Option<Arc<Hub>>, windows: &HashMap<usize, u64>, versions: &mut HashMap<u64, u64>) {
    for (key, tree) in a11y::Native.trees() {
        let Some((&window, _)) = windows.iter().find(|(_, k)| **k == key) else { continue; };
        let update = TreeUpdate { full: true, root: tree.root, focus: tree.focus, nodes: tree.nodes.values().cloned().collect(), ..Default::default() };
        let mut bytes = Vec::new(); makepad_a11y::wire::encode_update(&update, &mut bytes);
        versions.insert(key, tree.updates);
        if let Some(hub) = hub { hub.send(vec![AppToStudio::A11yUpdate { window, bytes }]); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wm_action_refusal_precedes_done_only_when_the_host_speaks_it() {
        let result = makepad_a11y::ActionResult::Fallback as u8;
        let refusal = || Some(String::from("declined"));
        assert!(matches!(action_replies(12, result, refusal(), 5).as_slice(), [
            AppToStudio::InputRefused { req: 12, reason }, AppToStudio::A11yActionDone { req: 12, result: done }
        ] if reason == "declined" && *done == result));
        for (version, refused) in [(4, refusal()), (5, None)] {
            assert!(matches!(action_replies(12, result, refused, version).as_slice(), [
                AppToStudio::A11yActionDone { req: 12, result: done }
            ] if *done == result));
        }
    }

    #[test]
    fn wm_type_refusal_precedes_its_completion() {
        assert!(matches!(type_replies(12, Some("declined".into()), 6).as_slice(), [
            AppToStudio::InputRefused { req: 12, reason }, AppToStudio::A11yTypeDone { req: 12 }
        ] if reason == "declined"));
        assert!(matches!(type_replies(13, None, 6).as_slice(), [AppToStudio::A11yTypeDone { req: 13 }]));
    }
}
