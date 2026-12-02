//! The process-free test desk and the workspace probes served by a remote WM.

use crate::shell::bar::{ShellBar, WorkspaceCell};
use crate::{test_action, App, ClientId, ClientSlot, DesktopStyle, LRect, WmAction, WmBuild, WmDesk};
use makepad_widgets::makepad_micro_serde::*;
use makepad_widgets::*;

/// `--test-desk` selects the Omarchy desktop without its process host.
pub fn requested() -> bool {
    std::env::args().any(|arg| arg == "--test-desk")
}

pub fn build() -> WmBuild {
    WmBuild {
        modules_only: true,
        style: DesktopStyle::Omarchy,
        title: "makepad-wm test desk".into(),
        ..Default::default()
    }
}

/// Separate from ordinary launch ids and adoption's ids (which start at 1 << 32).
pub(crate) const FIRST_STAND_IN: ClientId = 1 << 24;

mod wire {
    use makepad_widgets::makepad_micro_serde::*;

    #[derive(SerJson, Clone, Debug, PartialEq)]
    pub struct CellView {
        pub label: String,
        pub occupied: bool,
        pub focused: bool,
        pub fullscreen: Option<String>,
    }

    #[derive(SerJson, Clone, Debug, PartialEq)]
    pub struct SegView {
        pub screen: Option<String>,
        pub active: bool,
        pub hidden: bool,
        pub title: Option<String>,
        pub cells: Vec<CellView>,
    }

    #[derive(SerJson)]
    pub struct BarState {
        pub shown: Vec<SegView>,
        pub now: Vec<SegView>,
        pub painted: bool,
        pub ticks: u64,
        pub next_tick_frames: u32,
    }

    #[derive(SerJson)]
    pub struct SpaceState {
        pub desktop: Option<usize>,
        pub fullscreen: Option<u64>,
        pub clients: Vec<u64>,
    }

    #[derive(SerJson)]
    pub struct ScreenState {
        pub name: String,
        pub rect: [f64; 4],
        pub active: bool,
        pub cur: usize,
        pub focused: Option<u64>,
        pub spaces: Vec<SpaceState>,
    }

    #[derive(SerJson)]
    pub struct ClientState {
        pub client: u64,
        pub app: String,
        pub title: String,
        pub stand_in: bool,
    }

    pub struct StripState {
        pub screen: usize,
        pub open: bool,
        pub t: f64,
        pub thumbs: Vec<[f64; 4]>,
    }

    // micro_serde serializes slices of numbers. Serialize each fixed-size rect as a slice.
    impl SerJson for StripState {
        fn ser_json(&self, d: usize, s: &mut SerJsonState) {
            s.st_pre();
            s.field(d + 1, "screen");
            self.screen.ser_json(d + 1, s);
            s.conl();
            s.field(d + 1, "open");
            self.open.ser_json(d + 1, s);
            s.conl();
            s.field(d + 1, "t");
            self.t.ser_json(d + 1, s);
            s.conl();
            s.field(d + 1, "thumbs");
            let thumbs: Vec<&[f64]> = self.thumbs.iter().map(|r| r.as_slice()).collect();
            thumbs.ser_json(d + 1, s);
            s.st_post(d);
        }
    }

    #[derive(SerJson)]
    pub struct HistoryState {
        pub stored: usize,
        pub scrubbing: bool,
        pub pending: usize,
    }

    #[derive(SerJson)]
    pub struct DeskState {
        pub host_now: f64,
        pub history: HistoryState,
        pub screens: Vec<ScreenState>,
        pub clients: Vec<ClientState>,
        pub preview: Option<u64>,
        pub strip: Option<StripState>,
    }
}
pub(crate) use wire::*;

pub(crate) fn seg_view(screen: Option<&str>, cells: &[WorkspaceCell], title: Option<&str>, active: bool, hidden: bool) -> SegView {
    SegView {
        screen: screen.map(str::to_owned),
        active,
        hidden,
        title: title.map(str::to_owned),
        cells: cells.iter().map(|c| CellView {
            label: c.label.clone(),
            occupied: c.occupied,
            focused: c.focused,
            fullscreen: c.fullscreen_title.clone(),
        }).collect(),
    }
}

#[derive(DeJson)]
struct ActionArg { name: String }
#[derive(DeJson)]
struct OpenArg { title: String }
#[derive(DeJson)]
struct PreviewArg { requester: ClientId }
#[derive(SerJson, DeJson)]
struct ClientArg { client: ClientId }

fn rect(r: LRect) -> [f64; 4] {
    [r.x, r.y, r.w, r.h]
}

impl App {
    fn bar_state(&mut self, cx: &mut Cx) -> BarState {
        let bar = self.ui.widget(cx, ids!(shell_bar));
        let shown = bar.borrow::<ShellBar>().into_iter().flat_map(|bar| {
            bar.shown().into_iter().map(|(data, active, hidden)| {
                seg_view(data.screen.as_deref(), &data.workspaces, data.active_window.as_deref(), active, hidden)
            }).collect::<Vec<_>>()
        }).collect();
        let now = self.bar_workspace_view().iter().map(|part| {
            seg_view(part.screen.as_deref(), &part.cells, part.title.as_deref(), part.active, part.hidden)
        }).collect();
        let remaining = (1.0 - (cx.seconds_since_app_start() - self.tick_at)).max(0.0);
        BarState {
            shown,
            now,
            painted: self.draws > self.bar_shown_draw,
            ticks: self.ticks,
            next_tick_frames: (remaining * 60.0).ceil() as u32,
        }
    }

    fn desk_state(&self) -> DeskState {
        let state = self.state.as_ref().expect("desk_state needs a desk");
        let screens = state.screens.screens[..state.screens.live_count()].iter().enumerate().map(|(i, screen)| {
            let layout = &screen.layout;
            let spaces = layout.spaces.items().iter().enumerate().map(|(index, space)| SpaceState {
                desktop: layout.spaces.desktop_number(index),
                fullscreen: space.fullscreen_client(),
                clients: layout.clients_on(space.slot),
            }).collect();
            ScreenState {
                name: screen.name.clone(),
                rect: rect(screen.rect),
                active: i == state.screens.active,
                cur: layout.spaces.cur(),
                focused: layout.focused_client(),
                spaces,
            }
        }).collect();
        let mut clients: Vec<_> = state.clients.iter().map(|(&id, slot)| ClientState {
            client: id,
            app: slot.app.clone(),
            title: slot.display_title().to_owned(),
            stand_in: (FIRST_STAND_IN..self.next_stand_in).contains(&id) && slot.app == "stand-in",
        }).collect();
        clients.sort_by_key(|c| c.client);
        let strip = crate::spaces::app::strip_layout(state).map(|layout| StripState {
            screen: state.spaces.strip.screen,
            open: state.spaces.strip.open,
            t: state.spaces.strip.t(),
            thumbs: layout.cells.iter().map(|cell| rect(cell.thumb)).collect(),
        });
        let preview = self.preview_cache.active.as_ref().map(|active| active.client);
        let history = HistoryState {
            stored: state.history.stored(),
            scrubbing: state.history.scrubbing(),
            pending: state.history.pending(),
        };
        DeskState { host_now: crate::host::now(), history, screens, clients, preview, strip }
    }

    fn stand_in_open(&mut self, cx: &mut Cx, title: &str) -> ClientId {
        let id = self.next_stand_in;
        self.next_stand_in += 1;
        let area = self.desk_area(cx);
        let state = self.state_mut();
        state.clients.insert(id, ClientSlot::module(id, "stand-in", title));
        let gap = state.gap;
        state.layout_mut().insert(id, area, gap);
        if let Some(mut desk) = self.desk(cx).borrow_mut::<WmDesk>() {
            desk.with_run_view(cx, id, |_, _| ());
        }
        self.activate_client(cx, id);
        self.redraw_all(cx);
        id
    }

    fn stand_in_preview(&mut self, cx: &mut Cx, requester: ClientId) -> Result<ClientId, String> {
        if !(FIRST_STAND_IN..self.next_stand_in).contains(&requester)
            || !self.state_mut().clients.get(&requester).is_some_and(|slot| slot.app == "stand-in" && slot.closing.is_none())
        {
            return Err(format!("no live stand-in with client id {requester}"));
        }
        let id = self.next_stand_in;
        self.next_stand_in += 1;
        let mut slot = ClientSlot::module(id, "stand-in", "Quick Look");
        slot.is_preview = true;
        slot.takes_focus = false;
        self.state_mut().clients.insert(id, slot);
        if let Some(mut desk) = self.desk(cx).borrow_mut::<WmDesk>() {
            desk.with_run_view(cx, id, |_, _| ());
        }
        self.preview_cache.remember("stand-in", id);
        self.sync_geometry(cx);
        self.show_preview_float(cx, id);
        self.preview_cache.active = Some(crate::preview::ActivePreview {
            requester, viewer_app: "stand-in".into(), client: id, path: Default::default(),
        });
        self.redraw_all(cx);
        Ok(id)
    }

    fn stand_in_drop(&mut self, cx: &mut Cx, id: ClientId) -> Result<(), String> {
        if !(FIRST_STAND_IN..self.next_stand_in).contains(&id)
            || !self.state_mut().clients.get(&id).is_some_and(|slot| slot.app == "stand-in")
        {
            return Err(format!("no stand-in with client id {id}"));
        }
        // The hub, Wayland, domain and adoption paths call remove_client alone.
        // An update_bar here would hide a missing refresh in their shared path.
        self.remove_client(cx, id);
        Ok(())
    }

    pub(crate) fn test_desk_call(&mut self, cx: &mut Cx, tool: &str, args: &str) -> Option<Result<String, String>> {
        const OK: &str = r#"{"ok":true}"#;
        let result = match tool {
            "bar_state" | "desk_state" if self.state.is_none() => Err("no desk yet".into()),
            "bar_state" => Ok(self.bar_state(cx).serialize_json()),
            "desk_state" => Ok(self.desk_state().serialize_json()),
            "action" if self.test_desk => ActionArg::deserialize_json_strict(args).map_err(|e| e.to_string()).and_then(|arg| {
                match test_action(&arg.name) {
                    Some(WmAction::LaunchTerminal | WmAction::ToggleAi | WmAction::ToggleVr) | None => {
                        Err(format!("test desk refuses action `{}`", arg.name))
                    }
                    Some(action) => {
                        self.do_action(cx, action);
                        Ok(OK.into())
                    }
                }
            }),
            "stand_in_open" if self.test_desk => OpenArg::deserialize_json_strict(args).map_err(|e| e.to_string()).map(|arg| {
                ClientArg { client: self.stand_in_open(cx, &arg.title) }.serialize_json()
            }),
            "stand_in_drop" if self.test_desk => ClientArg::deserialize_json_strict(args).map_err(|e| e.to_string()).and_then(|arg| {
                self.stand_in_drop(cx, arg.client).map(|()| OK.into())
            }),
            "stand_in_preview" if self.test_desk => PreviewArg::deserialize_json_strict(args).map_err(|e| e.to_string()).and_then(|arg| {
                self.stand_in_preview(cx, arg.requester).map(|client| ClientArg { client }.serialize_json())
            }),
            _ => return None,
        };
        Some(result)
    }
}
