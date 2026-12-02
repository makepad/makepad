use makepad_micro_serde::*;
use makepad_test::{run_with_config, TestApp, TestConfig, TestError};
use std::cell::Cell as Counter;
use std::time::{Duration, Instant};

#[derive(DeJson, Clone, Debug, PartialEq)]
struct Cell {
    label: String,
    occupied: bool,
    focused: bool,
    fullscreen: Option<String>,
}

#[derive(DeJson, Clone, Debug, PartialEq)]
struct Seg {
    screen: Option<String>,
    active: bool,
    hidden: bool,
    title: Option<String>,
    cells: Vec<Cell>,
}

#[derive(DeJson)]
struct Bar {
    shown: Vec<Seg>,
    now: Vec<Seg>,
    painted: bool,
    ticks: u64,
    next_tick_frames: u32,
}

#[derive(DeJson, Debug, PartialEq)]
struct Space {
    desktop: Option<usize>,
    fullscreen: Option<u64>,
    clients: Vec<u64>,
}
#[derive(DeJson, Debug, PartialEq)]
struct Screen {
    name: String,
    rect: [f64; 4],
    active: bool,
    cur: usize,
    focused: Option<u64>,
    spaces: Vec<Space>,
}
#[derive(DeJson, Debug, PartialEq)]
struct Client {
    client: u64,
    app: String,
    title: String,
    stand_in: bool,
}
#[derive(DeJson)]
struct Strip {
    screen: usize,
    open: bool,
    t: f64,
    thumbs: Vec<[f64; 4]>,
}
#[derive(DeJson)]
struct History {
    stored: usize,
    scrubbing: bool,
    pending: usize,
}
#[derive(DeJson)]
struct State {
    host_now: f64,
    history: History,
    screens: Vec<Screen>,
    clients: Vec<Client>,
    preview: Option<u64>,
    strip: Option<Strip>,
}

#[derive(DeJson)]
struct Opened { client: u64 }

const BUDGET: Duration = Duration::from_secs(10);

struct Desk {
    app: TestApp,
    stale: Vec<String>,
    pointer_seq: Counter<u64>,
    body_start: Instant,
}

impl Drop for Desk {
    fn drop(&mut self) {
        eprintln!("test desk body {:.3}s", self.body_start.elapsed().as_secs_f64());
    }
}

impl Desk {
    fn run(test: &str, env: &[(&str, &str)], body: impl FnOnce(&mut Desk)) -> Result<(), TestError> {
        let mut config = TestConfig::current_package(env!("CARGO_MANIFEST_DIR"), env!("CARGO_PKG_NAME"), test)?;
        config.bin_name = Some("makepad-app-wm".into());
        config.visible = false;
        config.app_args = ["--virtual-clock", "--window", "1280x800@1", "--test-desk"].map(String::from).into();
        config.env.insert("MAKEPAD_MUTE".into(), "1".into());
        config.env.insert("MAKEPAD_WM_PORTAL".into(), "0".into());
        // Start the tree builder so both step 9 snapshots answer under the virtual clock.
        config.env.insert("MAKEPAD_A11Y".into(), "1".into());
        for &(k, v) in env {
            config.env.insert(k.into(), v.into());
        }

        let launch = Instant::now();
        run_with_config(config, |app| {
            app.try_step(2, false).expect("initial desk frames");
            let body_start = Instant::now();
            eprintln!("test desk launch {:.3}s", body_start.duration_since(launch).as_secs_f64());
            let mut desk = Desk { app, stale: Vec::new(), pointer_seq: Counter::new(0), body_start };
            body(&mut desk);
            assert!(desk.stale.is_empty(), "{:#?}", desk.stale);
        })
    }

    fn tool(&self, name: &str, args: &str) -> String {
        let lines = self.app.call_tool(BUDGET, &format!("wm.{name}"), args);
        for line in &lines {
            let answer = JsonValue::deserialize_json(line).expect("tool reply JSON");
            if let Some(result) = answer.get("Result").and_then(JsonValue::as_array).and_then(|a| a.first()) {
                assert!(result.get("outcome").and_then(|o| o.get("Ok")).is_some(), "wm.{name}: {line}");
                return result.get("text").and_then(JsonValue::as_str).expect("tool result text").into();
            }
        }
        panic!("wm.{name} gave no result: {lines:?}");
    }

    fn bar(&self) -> Bar {
        Bar::deserialize_json(&self.tool("bar_state", "{}")).expect("bar state")
    }

    fn state(&self) -> State {
        State::deserialize_json(&self.tool("desk_state", "{}")).expect("desk state")
    }

    fn step(&self, frames: u64) {
        self.app.try_step(frames, false).expect("step desk frames");
    }

    fn check_rest(&mut self) {
        self.step(90);
        // A status tick can redraw the bar when the displayed minute changes.
        if self.bar().next_tick_frames >= 58 {
            self.step(4);
        }
        let lines = self.app.try_command(BUDGET, &["settled"], &[]).expect("settled desk");
        let reasons = lines.iter().find_map(|line| {
            let reply = JsonValue::deserialize_json(line).ok()?;
            reply.get("reasons")?.as_array().cloned()
        }).unwrap_or_else(|| panic!("settled reply has no reasons array: {lines:?}"));
        if reasons.iter().any(|reason| matches!(reason.as_str().expect("settled reason"), "next_frame" | "redraw")) {
            self.stale.push(format!("a desk at rest asks for no frames: reasons {reasons:?} after 90 frames"));
        }
    }

    fn open(&self, title: &str) -> u64 {
        let args = format!(r#"{{"title":{}}}"#, title.serialize_json());
        Opened::deserialize_json(&self.tool("stand_in_open", &args)).expect("opened client").client
    }

    fn action(&self, name: &str) {
        self.tool("action", &format!(r#"{{"name":{}}}"#, name.serialize_json()));
    }

    fn open_float(&self, title: &str) -> u64 {
        let client = self.open(title);
        self.action("float");
        client
    }

    fn key(&self, kind: &str, code: &str) {
        let seq = self.user_seq().to_string();
        self.app.try_command(BUDGET, &["key"], &[("k", kind), ("c", code), ("if_user_seq", &seq)])
            .expect("desk key input between frames");
    }

    fn store_layout(&self, expected: usize) {
        self.key("up", "KeyA");
        // The settle timeout is 0.4 s on the virtual clock.
        self.step(24);
        self.step_until("settled layout stored", 60, |s| s.history.stored == expected);
    }

    fn pointer(&self, kind: &str, x: f64, y: f64) {
        self.app.try_command(BUDGET, &["mouse"], &[
            ("k", kind), ("x", &x.to_string()), ("y", &y.to_string()),
            ("if_user_seq", &self.pointer_seq.get().to_string()),
        ]).expect("strip pointer input between frames");
    }

    fn user_seq(&self) -> u64 {
        let lines = self.app.try_command(BUDGET, &["activity"], &[]).expect("desk activity");
        lines.iter().find_map(|line| {
            let reply = JsonValue::deserialize_json(line).ok()?;
            reply.get("user_seq")?.as_u64()
        }).unwrap_or_else(|| panic!("activity reply has no numeric user_seq: {lines:?}"))
    }

    fn drag_thumb(&self, from: usize, to: usize) {
        let thumbs = self.state().strip.expect("visible strip").thumbs;
        let center = |i: usize| {
            let [x, y, w, h] = thumbs[i];
            (x + w * 0.5, y + h * 0.5)
        };
        let (x, y) = center(from);
        let (neighbor_x, end_y) = center(to);
        let end_x = neighbor_x + if to > from { 10.0 } else { -10.0 };
        self.pointer_seq.set(self.user_seq());
        self.pointer("down", x, y);
        for i in 1..=4 {
            let t = f64::from(i) / 4.0;
            self.pointer("move", x + (end_x - x) * t, y + (end_y - y) * t);
        }
        self.pointer("up", end_x, end_y);
    }

    fn clear_of_tick(&self) {
        let left = self.bar().next_tick_frames;
        if left <= 4 {
            self.step(u64::from(left) + 1);
        }
    }

    fn follows(&mut self, what: &str, act: impl FnOnce(&Desk)) -> Bar {
        self.clear_of_tick();
        let before = self.bar();
        if before.shown != before.now {
            self.stale.push(format!("{what}: stale before the action"));
        }
        act(self);
        self.step(2);
        let after = self.bar();
        assert_eq!(before.ticks, after.ticks, "{what}: tick inside the two frames");
        if after.now == before.now {
            self.stale.push(format!("{what}: the action changed nothing"));
        }
        if after.shown != after.now {
            self.stale.push(format!("{what}: the bar shows {:?}, the desk has {:?}", after.shown, after.now));
        } else if !after.painted {
            self.stale.push(format!("{what}: the bar followed only when asked; no frame drew it"));
        }
        after
    }

    fn step_until(&self, what: &str, frames: u64, done: impl Fn(&State) -> bool) -> State {
        let mut remaining = frames;
        loop {
            let state = self.state();
            if done(&state) { return state; }
            assert!(remaining > 0, "{what}: still waiting after {frames} frames");
            let step = remaining.min(4);
            self.step(step);
            remaining -= step;
        }
    }
}

#[test]
fn the_bar_follows_a_strip_reorder_and_a_removal_within_two_frames() -> Result<(), TestError> {
    Desk::run("the_bar_follows_a_strip_reorder_and_a_removal_within_two_frames", &[], |desk| {
        let bar = desk.bar();
        let state = desk.state();
        assert_eq!(state.screens.len(), 1, "one test screen");
        assert!(state.clients.is_empty(), "a test desk starts empty");
        let screen = &state.screens[0];
        assert!(screen.active && screen.cur == 0 && screen.focused.is_none(), "the empty desktop is current");
        assert_eq!(screen.spaces, [Space { desktop: Some(1), fullscreen: None, clients: vec![] }]);
        assert_eq!(bar.shown, bar.now, "a test desk starts empty and its bar is fresh");
        assert_eq!(bar.shown.len(), 1);
        assert_eq!(bar.shown[0].cells, [Cell { label: "1".into(), occupied: false, focused: true, fullscreen: None }]);
        assert_eq!(bar.shown[0].title, None);

        let a = desk.open("Alpha");
        desk.step(2);
        let opened = desk.bar();
        assert_eq!(opened.shown[0].title.as_deref(), Some("Alpha"), "an opened window shows in the bar");
        assert!(opened.shown[0].cells[0].occupied);

        let first = desk.state().host_now;
        let before = desk.state().host_now;
        desk.step(30);
        let elapsed = desk.state().host_now - before;
        if first != before || (elapsed - 0.5).abs() > 1e-9 {
            desk.stale.push(format!("host_now should stay fixed without a step ({first} -> {before}) and advance 0.5 s in 30 frames (advanced {elapsed} s)"));
        }

        desk.action("space-new");
        desk.step(2);
        desk.action("space-strip");
        let state = desk.step_until("the strip opens", 60, |s| s.strip.as_ref().is_some_and(|strip| strip.open && strip.t == 1.0));
        let strip = state.strip.unwrap();
        assert_eq!(state.screens[strip.screen].spaces.len(), 2, "the strip has both desktops");
        assert_eq!(strip.thumbs.len(), 2);

        let occupied = |bar: &Bar| bar.now[0].cells.iter().map(|c| c.occupied).collect::<Vec<_>>();
        let after = desk.follows("strip reorder", |d| d.drag_thumb(0, 1));
        if occupied(&after) != [false, true] { desk.stale.push("strip reorder: expected Alpha on the second desktop".into()); }
        let after = desk.follows("strip reorder back", |d| d.drag_thumb(1, 0));
        if occupied(&after) != [true, false] { desk.stale.push("strip reorder back: expected Alpha on the first desktop".into()); }

        desk.action("space-strip");
        desk.action("space-1");
        desk.action("fullscreen");
        desk.step(2);
        let full = desk.bar();
        assert_eq!(full.shown[0].title.as_deref(), Some("Alpha"), "fullscreen title");
        assert!(full.shown[0].cells.iter().any(|c| c.label == "F" && c.fullscreen.as_deref() == Some("Alpha")), "fullscreen space for Alpha");

        let drop_client = |d: &Desk, id| { d.tool("stand_in_drop", &format!(r#"{{"client":{id}}}"#)); };
        let after = desk.follows("a fullscreen window removed with no successor", |d| drop_client(d, a));
        assert!(after.now[0].cells.iter().all(|c| c.label != "F") && after.now[0].title.is_none(), "the fullscreen space and its title leave with Alpha");
        let b = desk.open("Beta");
        desk.step(2);
        let after = desk.follows("the only window removed", |d| drop_client(d, b));
        assert_eq!(occupied(&after), [false, false], "both desktops are empty");
        assert!(after.now[0].title.is_none(), "no title after Beta leaves");

        desk.app.try_widget_snapshot().expect("arm the accessibility tree");
        desk.step(1);
        let nodes = desk.app.try_widget_snapshot().expect("published bar parts").nodes();
        let mut desktops: Vec<_> = nodes.iter().filter(|n| n.name.strip_prefix("Desktop ").is_some_and(|s| s.parse::<usize>().is_ok())).collect();
        desktops.sort_by(|a, b| a.bounds.x.total_cmp(&b.bounds.x));
        let names: Vec<_> = desktops.iter().map(|n| n.name.as_str()).collect();
        if names != ["Desktop 1", "Desktop 2"] || nodes.iter().any(|n| matches!(n.name.as_str(), "Alpha" | "Beta")) {
            desk.stale.push(format!("the published parts are the bar's own: desktop parts {names:?}, window titles {:?}", nodes.iter().filter(|n| matches!(n.name.as_str(), "Alpha" | "Beta")).map(|n| &n.name).collect::<Vec<_>>()));
        }
        desk.check_rest();
    })
}

#[test]
fn the_bar_follows_a_quick_look_panel_on_an_empty_desktop() -> Result<(), TestError> {
    Desk::run("the_bar_follows_a_quick_look_panel_on_an_empty_desktop", &[], |desk| {
        let requester = desk.open("Files");
        desk.action("space-new");
        desk.step(2);
        let initial = desk.state();
        let screen = &initial.screens[0];
        let current = &screen.spaces[screen.cur];
        assert_eq!(screen.spaces[0].clients, [requester], "Files stays on the first desktop");
        assert_eq!(current.desktop, Some(2), "the second desktop is current");
        assert!(current.clients.is_empty(), "the second desktop starts empty");
        assert_eq!(initial.preview, None, "Quick Look starts hidden");

        let mut opened = None;
        let shown = desk.follows("quick look shown", |d| {
            let reply = d.tool("stand_in_preview", &format!(r#"{{"requester":{requester}}}"#));
            opened = Some(Opened::deserialize_json(&reply).expect("opened preview").client);
        });
        let viewer = opened.expect("stand_in_preview returned a viewer");
        let state = desk.state();
        assert!(shown.now[0].cells[1].occupied, "the preview occupies desktop 2");
        assert_eq!(state.preview, Some(viewer), "Quick Look shows the new viewer");
        assert_eq!(state.screens[0].focused, None, "the preview leaves keyboard focus empty");

        let hidden = desk.follows("quick look hidden", |d| {
            let seq = d.user_seq().to_string();
            d.app.try_command(BUDGET, &["key"], &[("k", "down"), ("c", "Escape"), ("if_user_seq", &seq)])
                .expect("Escape between frames");
        });
        let state = desk.state();
        assert!(!hidden.now[0].cells[1].occupied, "desktop 2 is empty after Escape");
        assert_eq!(state.preview, None, "Escape hides Quick Look");
        assert!(state.clients.iter().any(|c| c.client == viewer), "the hidden viewer stays warm");

        for client in [viewer, requester] {
            desk.tool("stand_in_drop", &format!(r#"{{"client":{client}}}"#));
        }
        assert!(desk.state().clients.is_empty(), "both stand-ins were removed");
        desk.check_rest();
    })
}

#[test]
fn the_bar_follows_a_history_scrub_and_escape() -> Result<(), TestError> {
    Desk::run("the_bar_follows_a_history_scrub_and_escape", &[], |desk| {
        assert_eq!(desk.state().history.stored, 0, "fresh history");
        desk.open_float("Alpha");
        desk.store_layout(1);
        desk.open_float("Beta");
        desk.store_layout(2);
        assert_eq!(desk.bar().shown[0].title.as_deref(), Some("Beta"));

        let scrub = desk.follows("history scrub step", |d| {
            // Both floats are centered; the upper-left part of the desk is bare.
            let [x, y, w, h] = d.state().screens[0].rect;
            let x = (x + w * 0.1).to_string();
            let y = (y + h * 0.1).to_string();
            let seq = d.user_seq().to_string();
            d.app.try_command(BUDGET, &["mouse"], &[
                ("k", "scroll"), ("x", &x), ("y", &y), ("dy", "1"), ("logo", "1"),
                ("if_user_seq", &seq),
            ]).expect("SUPER + wheel over the desk");
        });
        assert!(desk.state().history.scrubbing, "wheel entered the scrub");
        assert_eq!(scrub.now[0].title.as_deref(), Some("Alpha"), "first snapshot focused Alpha");

        // Let the status tick paint Alpha so Escape has to change the displayed title itself.
        desk.step(u64::from(scrub.next_tick_frames) + 3);
        assert_eq!(desk.bar().shown[0].title.as_deref(), Some("Alpha"));
        let end = desk.follows("history scrub end", |d| d.key("down", "Escape"));
        assert!(!desk.state().history.scrubbing, "Escape ended the scrub");
        assert_eq!(end.now[0].title.as_deref(), Some("Beta"), "Escape restored the base focus");
    })
}

#[test]
fn the_bar_follows_history_placement_after_relaunch() -> Result<(), TestError> {
    const TEST: &str = "the_bar_follows_history_placement_after_relaunch";
    let home = std::env::temp_dir().join(format!("{TEST}-{}", std::process::id()));
    std::fs::create_dir(&home)?;
    let env = [("MAKEPAD_TEST_HOME", home.to_str().expect("test home path"))];
    let occupied = |bar: &Bar| bar.now[0].cells.iter().map(|c| c.occupied).collect::<Vec<_>>();
    let saved = Desk::run(TEST, &env, |desk| {
        desk.open_float("Alpha");
        desk.action("space-new");
        desk.open_float("Beta");
        desk.store_layout(1);
        assert_eq!(occupied(&desk.bar()), [true, true], "both source desktops occupied");
    });
    let placed = saved.and_then(|()| Desk::run(TEST, &env, |desk| {
        let initial = desk.bar();
        assert_eq!(initial.shown, initial.now, "restored desktop cells");
        assert_eq!(occupied(&initial), [false, false], "two empty desktops before opening clients");
        if initial.next_tick_frames <= 10 {
            desk.step(u64::from(initial.next_tick_frames) + 2);
        }
        assert!(desk.bar().next_tick_frames > 10, "enough frames before the placement tick");
        // Reverse launch order so the old client ids cannot establish the match.
        let beta = desk.open_float("Beta");
        let alpha = desk.open_float("Alpha");
        desk.step(2);
        assert_eq!(desk.state().history.pending, 2, "both windows await placement");
        assert_eq!(occupied(&desk.bar()), [true, false], "both windows opened on desktop 1");
        let after = desk.follows("history placement", |d| d.key("up", "KeyA"));
        let state = desk.state();
        assert_eq!(state.history.pending, 0, "key-up placed both windows");
        assert_eq!(occupied(&after), [true, true], "restored desktop occupancy");
        assert_eq!(state.screens[0].spaces[0].clients, [alpha], "Alpha returned to desktop 1");
        assert_eq!(state.screens[0].spaces[1].clients, [beta], "Beta returned to desktop 2");
    }));
    std::fs::remove_dir_all(&home)?;
    placed
}
