//! Phone navigation/input, sharing the WM's real clients and launch paths.
use crate::{mobile::*, mobile_surface::PhoneSurface, mobile_tiles::{self, Face, HomeOrder, Slot, PINNED}, *};
use makepad_widgets::makepad_platform::storage::{StorageResponse, StorageResult};
use makepad_widgets::hosted_view::{HostedFace, HostedTransition};
use makepad_widgets::makepad_platform::ime::{HostedKeyboard, InputMode};
use makepad_widgets::widget_async::{enter_isolate, leave_isolate};

#[derive(Clone, Copy, PartialEq, Eq)]
enum PhonePointerPhase { Down, Move, Up, Scroll }

/// How far (pt) a swipe from the bottom strip rises before it closes the settings page.
const SETTINGS_SWIPE_HOME: f64 = 40.0;
/// How far (pt) a finger may move on the settings page and still tap.
const SETTINGS_TAP_SLOP: f64 = 12.0;

impl App {
    pub(super) fn animate_phone(&mut self,cx:&mut Cx) {
        self.phone_frame=cx.new_next_frame();
        self.redraw_all(cx);
    }

    // --------------------------------------------------------------
    // Home tiles (mobile_tiles.rs)
    //
    // Clock, Weather and Photos live on the home page as compact faces of
    // the SAME client that opens full screen: one process (or one module
    // isolate), one model, one window. The home page launches a missing
    // one through the ordinary cargo path, keeps it out of the layout until
    // the person opens it, and tells every tile client which face to show.
    // --------------------------------------------------------------

    /// The compact viewport of `app`'s tile on the current phone screen.
    pub(crate) fn tile_viewport(&mut self, app: &str) -> Option<Vec2d> {
        let state = self.state_mut();
        let screen = state.phone.viewport;
        if screen.size.x < 1.0 || screen.size.y < 1.0 { return None; }
        PhoneSurface::home_layout(state.style.target, screen, state.phone.chrome, &state.launchable).tiles.into_iter().find(|s| s.app == app).map(|s| s.rect.size)
    }
    /// The full viewport an open app gets on this phone screen.
    fn full_viewport(&mut self) -> Vec2d {
        let phone = &self.state_mut().phone;
        let screen = phone.viewport;
        if screen.size.x < 1.0 { return dvec2(0.0, 0.0); }
        app_rect(screen, phone.chrome).size
    }
    /// Bind or launch a client per tile app, then send every tile client
    /// the face it should be showing. Cheap when nothing changed; called
    /// from the phone's animation frames and after every phone action.
    pub(super) fn sync_home_tiles(&mut self, cx: &mut Cx) {
        if !self.state.as_ref().is_some_and(|s| s.style.target.mobile()) { return; }
        let alive: Vec<ClientId> = self.state_mut().clients.keys().copied().collect();
        self.state_mut().phone.tiles.retain_clients(|c| alive.contains(&c));
        let now = host::now();
        let home_visible = self.state_mut().phone.home_visible();
        for (app, _) in mobile_tiles::tile_apps(&self.state_mut().launchable) {
            if self.state_mut().phone.tiles.client_of(app).is_some() { continue; }
            // A window of this app the person already has: its tile is one
            // more face of that window, never a second instance.
            let existing = self.state_mut().clients.iter()
                .filter(|(_, s)| s.app == app && !s.warm && !s.pane && !s.is_preview && s.closing.is_none())
                .map(|(c, _)| *c).min();
            if let Some(client) = existing {
                self.state_mut().phone.tiles.bind(app, client, false);
            } else if home_visible && self.state_mut().phone.tiles.may_launch(app, now) {
                self.launch_tile_client(cx, app);
            }
        }
        let (foreground, settled) = {
            let phone = &self.state_mut().phone;
            (phone.foreground(), phone.home_settled())
        };
        let full = self.full_viewport();
        let plan: Vec<(ClientId, Face, Vec2d)> = self.state_mut().phone.tiles.clients()
            .map(|t| (t.client, t.app.clone(), t.background))
            .collect::<Vec<_>>()
            .into_iter()
            .filter_map(|(client, app, background)| {
                let face = mobile_tiles::wanted_face(client, foreground, settled, background)?;
                let viewport = match face { Face::Full => full, Face::Tile => self.tile_viewport(&app)? };
                if viewport.x < 1.0 || viewport.y < 1.0 { return None; }
                self.state_mut().phone.tiles.pending(client, face, viewport).then_some((client, face, viewport))
            })
            .collect();
        for (client, face, viewport) in plan {
            // A crossfade tile app opening: its full face arrives with the
            // tile's place, so its picture stays put under the crossfade.
            let transition = (face == Face::Full).then(|| self.crossfade_transition(client, true)).flatten();
            self.send_face(cx, client, face, viewport, transition);
        }
        self.sync_module_grounds(cx);
    }
    /// Every module's capture is cleared to the module's own background,
    /// the way its own window would clear to `theme.color_bg_app`; the
    /// value follows the isolate's theme (an appearance change retints it).
    pub(super) fn sync_module_grounds(&mut self, cx: &mut Cx) {
        let modules: Vec<(ClientId, SplashVmId)> = self.module_host.instances().map(|i| (i.client, i.vm_id)).collect();
        for (client, vm_id) in modules {
            let ground = cx.with_script_vm_id(vm_id, |vm| {
                let theme = vm.module(id!(theme));
                vm.value(theme, id!(color_bg_app)).as_color()
            }).map(|c| crate::shell::rgb((c >> 24) as u8, (c >> 16) as u8, (c >> 8) as u8));
            if let Some(slot) = self.state_mut().clients.get_mut(&client) { slot.ground = ground; }
        }
    }
    /// The open/close transition for `client` if it is a crossfade tile app
    /// (mobile_tiles `crossfade_app`): the tile's rect relative to the
    /// app's viewport, the viewport, and the fade's length.
    fn crossfade_transition(&mut self, client: ClientId, opening: bool) -> Option<HostedTransition> {
        let state = self.state_mut();
        let tile = state.phone.tiles.get(client)?;
        if !mobile_tiles::crossfade_app(&tile.app) { return None; }
        let app = tile.app.clone();
        let screen = state.phone.viewport;
        if screen.size.x < 1.0 { return None; }
        let full = app_rect(screen, state.phone.chrome);
        let origin = PhoneSurface::launch_origin(state.style.target, screen, state.phone.chrome, &state.launchable, Some(&app));
        if origin.size.x < 1.0 || origin.size.x >= full.size.x - 0.5 { return None; }
        Some(HostedTransition {
            tile: [origin.pos.x - full.pos.x, origin.pos.y - full.pos.y, origin.size.x, origin.size.y],
            app: [full.size.x, full.size.y],
            opening,
            seconds: crate::mobile::OPEN_SECS,
        })
    }
    /// The app the person is dismissing is a crossfade tile app: tell it to
    /// glide its subject back into the tile before the tile face arrives.
    fn send_closing_transition(&mut self, cx: &mut Cx, client: ClientId) {
        let Some(transition) = self.crossfade_transition(client, false) else { return };
        let viewport = self.full_viewport();
        self.send_face(cx, client, Face::Full, viewport, Some(transition));
    }
    /// Tell one client which face to show, with the viewport that face
    /// gets, in ONE batch so the client never draws the new face at the
    /// old size. A process that has not announced its window yet is left
    /// for `replay_tile_face`; a module hears it in its own isolate.
    fn send_face(&mut self, cx: &mut Cx, client: ClientId, face: Face, viewport: Vec2d, transition: Option<HostedTransition>) -> bool {
        let json = HostedFace { mode: face.mode(), transition }.to_json();
        if self.module_host.is_module(client) {
            if let Some((root, vm_id)) = self.module_host.get(client).map(|i| (i.root.clone(), i.vm_id)) {
                let entry = enter_isolate(cx, vm_id);
                root.handle_event(cx, &Event::Custom(json), &mut Scope::empty());
                leave_isolate(cx, entry);
            }
            // A module draws inside the desk's own capture at exactly the
            // rect asked for: the face is confirmed the moment it is sent.
            let tiles = &mut self.state_mut().phone.tiles;
            tiles.note_sent(client, face, viewport);
            tiles.note_frame(client, viewport);
            self.animate_phone(cx);
            return true;
        }
        let dpi = if self.dpi_factor > 0.0 { self.dpi_factor } else { 1.0 };
        #[cfg(not(target_arch = "wasm32"))]
        if self.domains.owns(client) {
            // A domain of this process: the face goes as an app message (queued until its window
            // exists), the viewport straight to the HAL as the child's geometry. Its frames confirm
            // the face by size (domains.rs, ChildFrame).
            if !self.domains.send_message(client, json) { return false; }
            if viewport.x >= 1.0 && viewport.y >= 1.0 {
                self.desk(cx).borrow_mut::<WmDesk>().and_then(|mut d| d.with_domain_view(cx, client, |cx, v| v.ask_size(cx, viewport, dpi)));
            }
            self.state_mut().phone.tiles.note_sent(client, face, viewport);
            self.animate_phone(cx);
            return true;
        }
        let Some((sender, window_id)) = self.state_mut().clients.get(&client)
            .filter(|s| s.ready)
            .and_then(|s| s.sender.clone().map(|sender| (sender, s.window_id)))
        else { return false };
        let mut msgs = Vec::new();
        if viewport.x >= 1.0 && viewport.y >= 1.0 {
            msgs.push(StudioToApp::WindowGeomChange {
                    screen_origin: None,
                window_id, dpi_factor: dpi, left: 0.0, top: 0.0, width: viewport.x, height: viewport.y,
            });
        }
        msgs.push(StudioToApp::Custom(json));
        send_to_app(&sender, msgs);
        self.state_mut().phone.tiles.note_sent(client, face, viewport);
        let ticks = self.desk(cx).borrow_mut::<WmDesk>().and_then(|mut d| d.with_run_view(cx, client, |cx, v| {
            if face == Face::Full && viewport.x >= 1.0 && viewport.y >= 1.0 {
                v.hosted.prepare_size(cx, viewport, dpi);
            }
            v.hosted.tick_counts().0
        }));
        if let Some(ticks) = ticks {
            self.state_mut().phone.tiles.set_fence(client, ticks, host::now());
        }
        self.animate_phone(cx);
        true
    }
    /// CreateWindow arrived for a tile client: it gets its face before its
    /// first frame, so a tile never opens on a full-screen layout.
    pub(super) fn replay_tile_face(&mut self, cx: &mut Cx, client: ClientId) {
        let Some((app, background)) = self.state_mut().phone.tiles.get(client).map(|t| (t.app.clone(), t.background)) else { return };
        if !self.state_mut().style.target.mobile() {
            // On the desktop every window is its full self; the desk's
            // own tile hands it its geometry.
            if self.state_mut().phone.tiles.face_of(client) != Some(Face::Full) {
                self.send_face(cx, client, Face::Full, dvec2(0.0, 0.0), None);
            }
            return;
        }
        let (foreground, settled) = {
            let phone = &self.state_mut().phone;
            (phone.foreground(), phone.home_settled())
        };
        let face = mobile_tiles::wanted_face(client, foreground, settled, background).unwrap_or(Face::Full);
        let viewport = match face {
            Face::Full => self.full_viewport(),
            Face::Tile => self.tile_viewport(&app).unwrap_or(dvec2(0.0, 0.0)),
        };
        self.send_face(cx, client, face, viewport, None);
    }
    /// A frame from `client` landed: which face does it belong to? Tile
    /// clients answer by size (a stale frame from the previous viewport
    /// belongs to neither capture); every other client is in its full face.
    pub(super) fn note_client_frame_face(&mut self, cx: &mut Cx, client: ClientId, width: u32, height: u32) -> Option<Face> {
        let tiles = &mut self.state_mut().phone.tiles;
        if !tiles.is_tile_client(client) { return Some(Face::Full); }
        let dpi = if self.dpi_factor > 0.0 { self.dpi_factor } else { 1.0 };
        let size = dvec2(width as f64 / dpi, height as f64 / dpi);
        let acked = self.desk(cx).borrow_mut::<WmDesk>().and_then(|mut d| d.with_run_view(cx, client, |_, v| v.hosted.tick_counts().1)).unwrap_or(u64::MAX);
        let tiles = &mut self.state_mut().phone.tiles;
        let face = tiles.note_frame_acked(client, size, acked, host::now());
        if face.is_some() {
            if let Some(app) = tiles.get(client).map(|t| t.app.clone()) { tiles.note_healthy(&app); }
        }
        face
    }
    /// The person opened a tile client that was only ever a tile: seat it
    /// in the layout like any launch. Its face follows through
    /// `sync_home_tiles` once the phone state says it is in front.
    pub(super) fn promote_tile_client(&mut self, cx: &mut Cx, client: ClientId) {
        if !self.state_mut().phone.tiles.promote(client) { return; }
        let area = self.desk_area(cx);
        let state = self.state_mut();
        let gap = state.gap;
        state.layout_mut().insert(client, area, gap);
        log!("wm: home tile client {} opened as a window", client);
        self.update_bar(cx);
    }
    /// Leaving the phone: every tile client goes back to its full face;
    /// the tile it drew for is gone with the home page.
    pub(super) fn restore_tile_faces(&mut self, cx: &mut Cx) {
        let clients: Vec<ClientId> = self.state_mut().phone.tiles.clients().filter(|t| t.in_tile_face()).map(|t| t.client).collect();
        for client in clients {
            self.send_face(cx, client, Face::Full, dvec2(0.0, 0.0), None);
        }
    }
    /// Start `app_id` for its home tile: the same cargo launch (or module
    /// isolate) an ordinary open uses, minus the layout seat and the focus.
    fn launch_tile_client(&mut self, cx: &mut Cx, app_id: &str) {
        self.state_mut().phone.tiles.note_launch(app_id, host::now());
        let Some(app) = crate::clients::find_app(app_id) else { return };
        if self.apps.hosting(app_id) == Hosting::Module {
            if let Some(module) = self.apps.module(app_id) { self.launch_tile_module(cx, module); }
            return;
        }
        // a domain host (the phone under makepad run): the tile's app is a domain of this process,
        // started like an opened one but not seated in the layout and not focused
        #[cfg(not(target_arch = "wasm32"))]
        if self.domains.enabled {
            let id = self.start_domain_client(cx, &app, &[], false);
            self.state_mut().phone.tiles.bind(app_id, id, true);
            log!("wm: launched {} as client {} for its home tile (domain)", app.id, id);
            self.animate_phone(cx);
            return;
        }
        if !self.processes() { return; }
        let hub_port = self.state_mut().hub_port;
        if hub_port == 0 { return; }
        let id = self.next_id;
        self.next_id += 1;
        let lines = self.line_sender();
        let pool = cx.task_pool();
        let runner = self.apps.runner(&app.id);
        match spawn_client(&pool, &cx.thread_spawner(), &app, id, hub_port, None, None, &[], false, BuildPolicy::IfMissing, runner, lines) {
            Ok(slot) => {
                self.state_mut().clients.insert(id, slot);
                // The tile widget exists from now on: its ticks drive the
                // child and its captures show the build on the home page.
                self.desk(cx).borrow_mut::<WmDesk>().map(|mut d| d.with_run_view(cx, id, |cx, v| v.set_run_target(cx, id, 0, hub_port)));
                self.state_mut().phone.tiles.bind(app_id, id, true);
                log!("wm: launched {} as client {} for its home tile", app.id, id);
                self.animate_phone(cx);
            }
            Err(err) => log!("wm: home tile launch of {} failed: {}", app.id, err),
        }
    }
    pub(crate) fn launch_tile_module(&mut self, cx: &mut Cx, module: &'static dyn AppModule) {
        let open = match module.open_schema().empty_open() {
            Ok(open) => open,
            Err(e) => { log!("wm: {} cannot open without arguments: {}", module.id(), e); return; }
        };
        let id = self.next_id;
        self.next_id += 1;
        let viewport = self.tile_viewport(module.id()).unwrap_or_else(|| { let a = self.desk_area(cx); dvec2(a.w, a.h) });
        if let Err(e) = self.module_host.create(cx, id, module, open, viewport) {
            log!("wm: module {} failed to start for its home tile: {}", module.id(), e);
            return;
        }
        let Some((manifest, root, vm_id)) = self.module_host.get(id).map(|i| (i.manifest(), i.root.clone(), i.vm_id)) else { return };
        self.state_mut().clients.insert(id, clients::ClientSlot::module(id, module.id(), module.label()));
        self.desk(cx).borrow_mut::<WmDesk>().map(|mut d| {
            d.mark_module(id);
            d.with_module_view(cx, id, |cx, v| v.set_root(cx, id, vm_id, root));
        });
        // On the bus like any instance: opening it later changes nothing
        // the assistant can see except the window.
        if self.apps.pane_in_process() {
            self.pane_links.open_instance(cx, id, manifest);
        } else {
            let frame = self.ai_bus.register_local(id, manifest);
            self.send_to_pane(frame);
        }
        self.state_mut().phone.tiles.bind(module.id(), id, true);
        log!("wm: launched {} as client {} for its home tile (in-process)", module.id(), id);
        self.animate_phone(cx);
    }
    // --------------------------------------------------------------
    // The home page's order (mobile_tiles `HomeOrder`): arranged in edit
    // mode, kept as the `home.order` document in the WM's storage
    // namespace, the old favorites rule as the first-run default.
    // --------------------------------------------------------------

    /// The build's home apps in launcher order, then the shell's Settings.
    fn home_app_ids(&mut self) -> Vec<String> {
        let launchable=&self.state_mut().launchable;
        PhoneSurface::phone_apps(launchable).into_iter().map(|(id,_)|id).collect()
    }
    /// The order is valid for this build: the default until storage
    /// answers, reconciled with the apps the build has.
    pub(super) fn ensure_home_order(&mut self) {
        let ids=self.home_app_ids();
        let refs: Vec<&str>=ids.iter().map(String::as_str).collect();
        let phone=&mut self.state_mut().phone;
        if phone.home.icons.is_empty() && phone.home.dock.is_empty() {
            phone.home=HomeOrder::default_for(&refs,&PINNED);
        } else {
            phone.home.reconcile(&refs);
        }
    }
    /// Ask storage for the saved order; the answer lands in
    /// `home_order_response`.
    pub(super) fn load_home_order(&mut self,cx:&mut Cx) {
        self.home_order_request=Some(cx.storage(host::STORAGE).get(cx,host::HOME_ORDER_KEY));
        self.shell_look_request=Some(cx.storage(host::STORAGE).get(cx,host::SHELL_LOOK_KEY));
    }
    pub(super) fn home_order_response(&mut self,cx:&mut Cx,responses:&[StorageResponse]) {
        let Some(id)=self.home_order_request else {return};
        let Some(response)=responses.iter().find(|r|r.request_id==id) else {return};
        self.home_order_request=None;
        if self.state.is_none() {return;}
        if let Ok(StorageResult::Value(Some(bytes)))=&response.result {
            if let Some(order)=HomeOrder::from_document(bytes) {
                self.state_mut().phone.home=order;
            }
        }
        self.state_mut().phone.home_order_loaded=true;
        self.ensure_home_order();
        self.redraw_all(cx);
    }
    /// The home screen's look switcher: 0 light, 1 dark (the Android
    /// skin), 2 the iOS skin (in the current appearance). Applied live —
    /// the shell and every hosted app restyle in place, none restarts —
    /// and kept as `shell.look` in the WM's storage.
    pub(super) fn set_phone_look(&mut self,cx:&mut Cx,look:u8) {
        use crate::desktop::DesktopStyle;
        let (style,dark)=match look {
            0=>(DesktopStyle::Android,false),
            1=>(DesktopStyle::Android,true),
            _=>(DesktopStyle::Ios,self.state_mut().style.dark),
        };
        let current=self.state_mut().style.clone();
        if current.target==style && current.dark==dark {return;}
        self.state_mut().style.dark=dark;
        self.set_desktop_style(cx,style);
        let doc=format!("{}-{}",if style==DesktopStyle::Ios {"ios"} else {"android"},if dark {"dark"} else {"light"});
        let _=cx.storage(host::STORAGE).set(cx,host::SHELL_LOOK_KEY,doc.into_bytes());
        self.animate_phone(cx);
    }
    /// The saved look (`shell.look`), applied once storage answers.
    pub(super) fn shell_look_response(&mut self,cx:&mut Cx,responses:&[StorageResponse]) {
        let Some(id)=self.shell_look_request else {return};
        let Some(response)=responses.iter().find(|r|r.request_id==id) else {return};
        self.shell_look_request=None;
        if self.state.is_none() || !self.state_mut().style.target.mobile() {return;}
        let Ok(StorageResult::Value(Some(bytes)))=&response.result else {return};
        let look=match std::str::from_utf8(bytes).unwrap_or("") {
            "android-light"=>0,
            "android-dark"=>1,
            "ios-light"|"ios-dark"=>2,
            _=>return,
        };
        if look==2 {self.state_mut().style.dark=bytes.ends_with(b"dark");}
        self.set_phone_look(cx,look);
    }
    /// The person arranged something: the document replaces the old one.
    fn save_home_order(&mut self,cx:&mut Cx) {
        let doc=self.state_mut().phone.home.to_document();
        let _=cx.storage(host::STORAGE).set(cx,host::HOME_ORDER_KEY,doc);
    }
    /// The home page's grid and dock for the current screen.
    fn home_geometry(&mut self)->(mobile_tiles::HomeLayout,Rect) {
        let state=self.state_mut();
        let screen=state.phone.viewport;
        (PhoneSurface::home_layout(state.style.target,screen,state.phone.chrome,&state.launchable),PhoneSurface::home_dock(screen,state.phone.chrome))
    }
    /// The slot a finger at `p` is over while an icon is carried.
    fn drop_slot_at(&mut self,p:Vec2d)->Option<Slot> {
        let (layout,dock)=self.home_geometry();
        let phone=&self.state_mut().phone;
        let from_page=phone.edit.drag.as_ref().is_some_and(|d|matches!(d.slot,Slot::Icon(_)));
        mobile_tiles::slot_at(&layout,dock,phone.home.icons.len(),phone.home.dock.len(),from_page,p)
    }
    /// Pick `id` up under the finger at `p`: the icon keeps its offset to
    /// the finger, so it never jumps.
    fn begin_icon_drag(&mut self,id:&str,p:Vec2d) {
        let (layout,dock)=self.home_geometry();
        let phone=&mut self.state_mut().phone;
        let Some(slot)=phone.home.slot_of(id) else {return};
        let cell=match slot {
            Slot::Icon(i)=>mobile_tiles::favorite_cell(&layout,i),
            Slot::Dock(i)=>mobile_tiles::dock_cell(dock,phone.home.dock.len(),i),
        };
        let centre=cell.pos+cell.size*0.5;
        phone.edit.drag=Some(IconDrag{id:id.to_string(),slot,pos:p,grab:p-centre});
    }
    pub(super) fn configure_phone_mode(&mut self,cx:&mut Cx,previous:desktop::DesktopStyle,style:desktop::DesktopStyle) {
        self.cancel_phone_input(cx);
        let window=self.ui.window(cx,ids!(main_window));
        if style.mobile() && !previous.mobile() {
            let size=window.get_inner_size(cx);
            let focused=self.state_mut().layout().focused_client();
            let desktop_clients=self.state_mut().layout().all_clients();
            let phone=&mut self.state_mut().phone;
            phone.desktop_size=Some(size);phone.desktop_style=previous;
            phone.desktop_clients=desktop_clients;
            phone.client=focused;phone.navigate(PhoneScreen::Home);
            phone.openness=0.0;phone.overview=0.0;
            if !cfg!(any(target_os="ios",target_os="android")) {window.resize(cx,phone_size(style));}
        }else if !style.mobile() && previous.mobile() {
            self.dismiss_phone_keyboard(cx);
            self.restore_tile_faces(cx);
            let size=self.state_mut().phone.desktop_size.take().unwrap_or(dvec2(1400.0,900.0));
            if !cfg!(any(target_os="ios",target_os="android")) {window.resize(cx,size);}
            // Apps first opened on a phone have no desktop restore geometry.
            // Give them normal desktop windows; retain pre-phone user geometry.
            let state=self.state_mut();
            let retained=std::mem::take(&mut state.phone.desktop_clients);
            state.layout_mut().desktop.windows.retain(|w|retained.contains(&w.client));
            let area=LRect::new(0.0,36.0,size.x,(size.y-90.0).max(1.0));
            for client in state.layout().all_clients() {state.layout_mut().desktop.ensure(client,area);}
            state.layout_mut().restack();
        }else if style.mobile() && previous!=style {
            let current=window.get_inner_size(cx);
            let size=phone_size(style);
            if !cfg!(any(target_os="ios",target_os="android")) {
                window.resize(cx,if current.x>current.y {dvec2(size.y,size.x)}else{size});
            }
        }
        // The simulator's controls strip above a phone-shaped desktop; on
        // the phone itself the OS owns rotation and appearance and the
        // whole bar goes, so the desk is the screen.
        let strip=style.mobile() && self.state_mut().phone.chrome.controls_strip();
        self.ui.widget(cx,ids!(desktop_controls)).set_visible(cx,!style.mobile());
        self.ui.widget(cx,ids!(phone_controls)).set_visible(cx,strip);
        self.ui.widget(cx,ids!(bar)).set_visible(cx,!style.mobile() || strip);
        // The strip's spacer follows the bar (see `sync_bar_placement`).
        self.sync_bar_placement(cx);
        self.ui.widget(cx,ids!(shell_ai_pane)).set_visible(cx,!style.mobile());
        self.phone_time=0.0;
        if style.mobile() {self.ensure_home_order();}
        self.animate_phone(cx);
    }
    /// The app's simulated finger is taken away (see `cancel_phone_finger`).
    pub(super) fn cancel_app_finger(&mut self,cx:&mut Cx) {
        if let Some(mut desk)=self.desk(cx).borrow_mut::<WmDesk>() {desk.cancel_phone_finger(cx);}
    }
    /// The one reset for everything the phone's pointer owns, when it is
    /// taken away rather than released (rotation, a style switch, a new
    /// window size, lost focus): the app's simulated finger is cancelled
    /// (no click, no fling, captures retired) and the shell's gesture is
    /// dropped with every half-dragged surface settling from rest. No
    /// release action runs; the frame chain winds down as the springs rest.
    pub(super) fn cancel_phone_input(&mut self,cx:&mut Cx) {
        if let Some(mut desk)=self.desk(cx).borrow_mut::<WmDesk>() {desk.cancel_phone_finger(cx);}
        if self.state.is_none() {return;}
        if self.state_mut().phone.cancel_gesture() {self.save_home_order(cx);}
        self.animate_phone(cx);
    }
    /// The simulated finger's moves and lift, before any shell surface can
    /// take them (lib.rs calls this ahead of the menus and the toolbar).
    pub(super) fn phone_finger_route(&mut self,cx:&mut Cx,event:&Event)->bool {
        if !matches!(event,Event::MouseMove(_)|Event::MouseDown(_)|Event::MouseUp(_)) {return false;}
        let Some(state)=self.state.as_ref() else {return false};
        if !state.style.target.mobile() {return false;}
        let (front,accepts)=(state.phone.foreground(),state.phone.accepts_app_input());
        self.desk(cx).borrow_mut::<WmDesk>().is_some_and(|mut d|d.phone_finger_route(cx,event,front,accepts))
    }
    pub(super) fn phone_toolbar_hit(&self,cx:&Cx,p:Vec2d)->Option<PhoneHit> {
        if !self.state.as_ref().is_some_and(|s|s.style.target.mobile()) {return None;}
        self.ui.widget(cx,ids!(phone_controls)).borrow::<PhoneSurface>().and_then(|s|s.hit(p))
    }
    pub(super) fn phone_animation_event(&mut self,cx:&mut Cx,event:&Event) {
        if let Some(frame)=self.phone_frame.is_event(event) {
            if self.state.as_ref().is_some_and(|s|s.style.target.mobile()) {
                let dt=if self.phone_time==0.0 {1.0/60.0}else{(frame.time-self.phone_time).clamp(0.001,0.05)};
                self.phone_time=frame.time;
                let since_start = cx.seconds_since_app_start();
                let phone = &mut self.state_mut().phone;
                phone.wallpaper_time = frame.time;
                phone.frame_clock_delta = frame.time - since_start;
                let moving = phone.step(dt);
                // A finger resting on a home icon this long picks it up:
                // edit mode opens and the icon lifts under the finger.
                let press = phone.gesture.as_mut().filter(|g| g.screen == PhoneScreen::Home && !g.bottom && g.long_press_due(frame.time)).map(|g| {
                    g.long_pressed = true;
                    (g.hit.clone(), g.last)
                });
                if let Some((hit, p)) = press {
                    if let Some(PhoneHit::App(id)) = hit {
                        if self.state_mut().phone.home.slot_of(&id).is_some() {
                            self.state_mut().phone.enter_edit(frame.time);
                            self.begin_icon_drag(&id, p);
                        }
                    }
                }
                // Frames only while something moves, a finger is down, edit
                // mode jiggles, or for a second after: the phone at rest
                // paints nothing.
                let active = self.state_mut().phone.wants_frames(frame.time, moving);
                // The wallpaper runs down slowly after that, then the phone
                // paints nothing.
                let wallpaper = self.state_mut().phone.step_wallpaper(dt, active);
                let wants = active || wallpaper;
                // The shell's haptics (Launcher's call sites).
                for h in std::mem::take(&mut self.state_mut().phone.haptics) {
                    use crate::launcher_motion::Haptic;
                    cx.haptic_feedback(match h { Haptic::Click => HapticFeedback::Click, Haptic::VirtualKey => HapticFeedback::VirtualKey, Haptic::Tick => HapticFeedback::Tick });
                }
                if wants {self.phone_frame=cx.new_next_frame();}
                // The tiles follow the phone state every frame: a window
                // takes its compact face only once its dismissal settled.
                self.sync_home_tiles(cx);
                self.redraw_all(cx);
            }
        }
    }
    pub(super) fn sync_phone_keyboard(&mut self,cx:&mut Cx) {
        if !self.state.as_ref().is_some_and(|s|s.style.target.mobile()) {return;}
        let client=self.state_mut().phone.foreground();
        if let Some(client)=client.filter(|c|self.module_host.is_module(*c)) {
            self.state_mut().phone.ime.insert(client,cx.hosted_ime_state());
        }
        let phone=&mut self.state_mut().phone;
        let visible=!cfg!(any(target_os="ios",target_os="android"))
            && ((phone.screen==PhoneScreen::Drawer && phone.search_focused)
                || client.and_then(|c|phone.ime.get(&c)).is_some_and(|ime|ime.visible));
        let height=if visible {phone.keyboard_height()}else{0.0};
        if height==phone.keyboard_sent_height && (height==0.0 || phone.keyboard_client==client) {return;}
        let old=phone.keyboard_client;
        phone.keyboard_target=height;phone.keyboard_sent_height=height;phone.keyboard_client=client;
        if visible {
            let ime=client.and_then(|c|phone.ime.get(&c)).copied().unwrap_or_default();
            phone.symbols=matches!(ime.input_mode,InputMode::Numeric|InputMode::Decimal|InputMode::Tel);
        }
        if old!=client {if let Some(old)=old {self.send_phone_keyboard(cx,old,0.0,false);}}
        if let Some(client)=client {self.send_phone_keyboard(cx,client,height,false);}
        self.animate_phone(cx);
    }
    fn send_phone_keyboard(&mut self,cx:&mut Cx,client:ClientId,height:f64,dismiss:bool) {
        let keyboard=HostedKeyboard {height,dismiss};
        if self.module_host.is_module(client) {
            if dismiss {cx.text_ime_was_dismissed();}
            if let Some((root,vm_id))=self.module_host.get(client).map(|i|(i.root.clone(),i.vm_id)) {
                let time=cx.seconds_since_app_start();
                let event=if height>0.0 {VirtualKeyboardEvent::WillShow{time,height,duration:0.22,ease:makepad_platform::event::Ease::OutCubic}}
                    else{VirtualKeyboardEvent::WillHide{time,height:0.0,duration:0.22,ease:makepad_platform::event::Ease::OutCubic}};
                let entry=enter_isolate(cx,vm_id);
                root.handle_event(cx,&Event::VirtualKeyboard(event),&mut Scope::empty());
                leave_isolate(cx,entry);
            }
        }else if let Some(sender)=self.state_mut().clients.get(&client).and_then(|s|s.sender.as_ref()) {
            send_to_app(sender,vec![StudioToApp::Custom(keyboard.to_json())]);
        }
    }
    fn dismiss_phone_keyboard(&mut self,cx:&mut Cx) {
        if self.state_mut().phone.search_focused {
            if let Some(mut desk)=self.desk(cx).borrow_mut::<WmDesk>() {
                desk.dismiss_phone_search(cx,&mut self.state_mut().phone,false);
            }
        }
        if let Some(client)=self.state_mut().phone.keyboard_client {
            self.send_phone_keyboard(cx,client,0.0,true);
            if let Some(ime)=self.state_mut().phone.ime.get_mut(&client) {ime.visible=false;}
        }
        self.state_mut().phone.keyboard_target=0.0;
        self.animate_phone(cx);
    }
    pub(crate) fn phone_action(&mut self,cx:&mut Cx,hit:PhoneHit) {
        // Anything that changes what is in front, or who takes input, takes
        // the app's finger away first — at once, not at the next pointer event.
        if !matches!(hit,PhoneHit::Key(_)|PhoneHit::Shift|PhoneHit::Symbols|PhoneHit::HideKeyboard
            |PhoneHit::ClearSearch|PhoneHit::CancelSearch|PhoneHit::Appearance) {
            self.cancel_app_finger(cx);
        }
        // In edit mode an icon is for arranging, not launching.
        if self.state_mut().phone.edit.active && matches!(hit,PhoneHit::App(_)) {return;}
        match hit {
            PhoneHit::App(app) if app==SETTINGS_APP=>{
                crate::jit_cache::refresh();
                let phone=&mut self.state_mut().phone;
                phone.drawer_scroll=0.0;phone.drawer_fling=0.0;phone.settings=1;
            }
            PhoneHit::App(app)=>{
                // A running window of the app, a home tile's own client
                // included: the same client opens, never a second one.
                let existing=self.state_mut().clients.iter().filter(|(_,slot)|slot.app==app && !slot.warm && !slot.pane && !slot.is_preview && slot.closing.is_none()).map(|(c,_)|*c).min();
                if let Some(client)=existing {self.activate_client(cx,client);}
                else {self.launch_app(cx,&app);}
            },
            PhoneHit::Card(client)=>self.activate_client(cx,client),
            PhoneHit::Home=>{
                // A crossfade tile app leaving for its tile glides its
                // picture back into place under the fade.
                let leaving=self.state_mut().phone.foreground();
                self.state_mut().phone.navigate(PhoneScreen::Home);
                if let Some(client)=leaving {self.send_closing_transition(cx,client);}
            }
            PhoneHit::Recents=>self.state_mut().phone.navigate(PhoneScreen::Recents),
            PhoneHit::Drawer=>self.state_mut().phone.navigate(PhoneScreen::Drawer),
            PhoneHit::Done=>self.state_mut().phone.leave_edit(),
            PhoneHit::Rotate=>{
                let window=self.ui.window(cx,ids!(main_window));let size=window.get_inner_size(cx);
                self.cancel_phone_input(cx);
                window.resize(cx,dvec2(size.y,size.x));
            }
            PhoneHit::Style=>self.open_style_menu(cx),
            PhoneHit::Look(look)=>self.set_phone_look(cx,look),
            PhoneHit::SettingsClose=>self.state_mut().phone.settings=0,
            PhoneHit::SettingsPage=>{}
            PhoneHit::Theme(name)=>self.set_theme(cx,&name),
            PhoneHit::ClearCache=>self.state_mut().phone.settings=2,
            PhoneHit::CancelClear=>self.state_mut().phone.settings=1,
            PhoneHit::ConfirmClear=>{crate::jit_cache::request_clear();self.state_mut().phone.settings=1;}
            PhoneHit::Restart=>crate::jit_cache::restart(),
            PhoneHit::Appearance=>{
                let focused=self.state_mut().phone.search_focused;
                self.toggle_desktop_appearance(cx);
                if focused {
                    if let Some(mut desk)=self.desk(cx).borrow_mut::<WmDesk>() {desk.focus_phone_search(cx,&mut self.state_mut().phone);}
                }
            }
            PhoneHit::Desktop=>{let style=self.state_mut().phone.desktop_style;self.set_desktop_style(cx,style);}
            PhoneHit::HideKeyboard=>self.dismiss_phone_keyboard(cx),
            PhoneHit::ClearSearch=>{
                if let Some(mut desk)=self.desk(cx).borrow_mut::<WmDesk>() {desk.clear_phone_search(cx,&mut self.state_mut().phone);}
            }
            PhoneHit::CancelSearch=>{
                if let Some(mut desk)=self.desk(cx).borrow_mut::<WmDesk>() {desk.dismiss_phone_search(cx,&mut self.state_mut().phone,true);}
            }
            PhoneHit::Shift=>{let p=&mut self.state_mut().phone;p.shift=!p.shift;}
            PhoneHit::Symbols=>{let p=&mut self.state_mut().phone;p.symbols=!p.symbols;}
            PhoneHit::Key(key)=>self.type_phone_key(cx,&key),
            PhoneHit::Back=>{
                if self.state_mut().phone.keyboard_target>0.0 {self.dismiss_phone_keyboard(cx);}
                else {self.phone_back(cx);}
            }
        }
        self.sync_phone_keyboard(cx);
        self.sync_home_tiles(cx);
        self.animate_phone(cx);
    }
    fn phone_back(&mut self,cx:&mut Cx) {
        if self.state_mut().phone.settings!=0 {self.state_mut().phone.settings=0;return;}
        if self.state_mut().phone.screen != PhoneScreen::App {
            self.state_mut().phone.navigate(PhoneScreen::Home);
            return;
        }
        let Some(client)=self.state_mut().phone.client else{return};
        if let Some((root,vm_id))=self.module_host.get(client).map(|i|(i.root.clone(),i.vm_id)) {
            let event=Event::BackPressed{handled:std::cell::Cell::new(false)};
            let entry=enter_isolate(cx,vm_id);
            root.handle_event(cx,&event,&mut Scope::empty());
            leave_isolate(cx,entry);
            if matches!(event,Event::BackPressed{handled} if !handled.get()) {self.state_mut().phone.navigate(PhoneScreen::Home);}
        }else if let Some(sender)=self.state_mut().clients.get(&client).and_then(|s|s.sender.as_ref()) {
            send_to_app(sender,vec![StudioToApp::Custom(makepad_platform::ime::HostedBack::default().to_json())]);
        }else{
            // a domain (the phone under makepad run): it answers through a child message
            #[cfg(not(target_arch = "wasm32"))]
            if !self.domains.send_message(client,makepad_platform::ime::HostedBack::default().to_json()) {
                self.state_mut().phone.navigate(PhoneScreen::Home);
            }
        }
    }
    fn type_phone_key(&mut self,cx:&mut Cx,key:&str) {
        let event=match key {
            "backspace"=>Event::KeyDown(KeyEvent{key_code:KeyCode::Backspace,..Default::default()}),
            "return"=>Event::KeyDown(KeyEvent{key_code:KeyCode::ReturnKey,..Default::default()}),
            _=>Event::TextInput(TextInputEvent{input:key.into(),..Default::default()}),
        };
        if self.state_mut().phone.search_focused {
            self.phone_search_event(cx,&event);
            if let Event::KeyDown(key)=event {self.phone_search_event(cx,&Event::KeyUp(key));}
            if key.chars().count()==1 {self.state_mut().phone.shift=false;}
            return;
        }
        let Some(client)=self.state_mut().phone.foreground() else{return};
        if self.module_host.is_module(client) {
            if let Some((root,vm_id))=self.module_host.get(client).map(|i|(i.root.clone(),i.vm_id)) {
                let entry=enter_isolate(cx,vm_id);
                root.handle_event(cx,&event,&mut Scope::empty());
                if let Event::KeyDown(key)=event {root.handle_event(cx,&Event::KeyUp(key),&mut Scope::empty());}
                leave_isolate(cx,entry);
            }
        }else if let Some(slot)=self.state_mut().clients.get(&client) {
            let mut messages = Vec::new();
            let by = cx.injected_by();
            match event {
                Event::KeyDown(key)=>makepad_app_host::hosted::append_input(&mut messages, by, [StudioToApp::KeyDown(key), StudioToApp::KeyUp(key)]),
                Event::TextInput(text)=>makepad_app_host::hosted::append_input(&mut messages, by, [StudioToApp::TextInput(text)]),
                _=>{}
            }
            slot.send_input_batch(messages);
        }
        if key.chars().count()==1 {self.state_mut().phone.shift=false;}
    }
    pub(super) fn phone_key(&mut self,cx:&mut Cx,e:&KeyEvent)->bool {
        if !self.state_mut().style.target.mobile() {return false;}
        if e.key_code==KeyCode::Escape || e.key_code==KeyCode::Back {
            self.phone_action(cx,PhoneHit::Back);
            return true;
        }
        if e.key_code==KeyCode::Tab && e.modifiers.alt {self.phone_action(cx,PhoneHit::Recents);return true;}
        !self.state_mut().phone.accepts_app_input()
    }
    pub(super) fn phone_search_event(&mut self,cx:&mut Cx,event:&Event)->bool {
        let Some(state)=self.state.as_ref() else{return false};
        if matches!(event,Event::KeyDown(_)|Event::KeyUp(_)|Event::TextInput(_)|Event::TextCopy(_)|Event::TextCut(_))
            && self.ui.widget(cx,ids!(shell_menu)).borrow::<ShellMenu>().is_some_and(|menu|menu.is_open()) {return false;}
        let old=(state.phone.search_focused,state.phone.search_query.clone());
        let handled=if let Some(mut desk)=self.desk(cx).borrow_mut::<WmDesk>() {
            desk.phone_search_event(cx,event,self.state_mut())
        }else{false};
        let phone=&self.state_mut().phone;
        if old!=(phone.search_focused,phone.search_query.clone()) {
            self.sync_phone_keyboard(cx);
            self.animate_phone(cx);
        }
        handled
    }
    pub(super) fn phone_pointer(&mut self,cx:&mut Cx,event:&Event)->bool {
        if !self.state_mut().style.target.mobile() {return false;}
        // The OS took the shell's touch away (a system gesture, an alert):
        // not a release — nothing navigates; every half-dragged surface
        // settles from rest.
        if let Event::FingerCancel(e)=event {
            let owned=self.state_mut().phone.touch;
            if owned.is_some_and(|uid|e.digit_id==live_id_num!(touch,uid).into()) {
                self.cancel_phone_input(cx);
                return true;
            }
            return false;
        }
        if let Event::TouchUpdate(update) = event {
            use makepad_platform::event::TouchState;
            let owned = self.state_mut().phone.touch;
            let point = if let Some(uid) = owned {
                update.touches.iter().find(|p| p.uid == uid)
            } else {
                update.touches.iter().find(|p| p.state == TouchState::Start)
            };
            let Some(point) = point else { return owned.is_some() || !self.state_mut().phone.accepts_app_input(); };
            let phase = match point.state {
                TouchState::Start => PhonePointerPhase::Down,
                TouchState::Move => PhonePointerPhase::Move,
                TouchState::Stop => PhonePointerPhase::Up,
                // Only the owned touch can be a `Cancel` here, since we pick up others on their `Start`.
                TouchState::Cancel => {
                    self.cancel_phone_input(cx);
                    return true;
                }
                TouchState::Stable => return owned.is_some() || !self.state_mut().phone.accepts_app_input(),
            };
            // The touch's own clock mapped onto the frame clock, once per
            // touch so its samples keep their spacing (the velocity).
            if point.state == TouchState::Start {
                let now = cx.seconds_since_app_start() + self.state_mut().phone.frame_clock_delta;
                self.state_mut().phone.touch_time_offset = now - point.time;
            }
            let time = point.time + self.state_mut().phone.touch_time_offset;
            let handled = self.phone_pointer_at(cx, phase, point.abs, time, true, 0.0);
            // The touch stays ours to its end: a gesture follows it, and the
            // settings page acts on its release (unowned, the release would
            // never come back here: only starting touches are looked for).
            if point.state == TouchState::Start && handled
                && (self.state_mut().phone.gesture.is_some() || self.state_mut().phone.settings != 0) {
                self.state_mut().phone.touch = Some(point.uid);
            }
            if point.state == TouchState::Stop { self.state_mut().phone.touch = None; }
            return handled || owned.is_some();
        }
        let (phase, p, time, primary, scroll) = match event {
            Event::MouseDown(e) => (PhonePointerPhase::Down, e.abs, e.time, e.button.contains(MouseButton::PRIMARY), 0.0),
            Event::MouseMove(e) => (PhonePointerPhase::Move, e.abs, e.time, true, 0.0),
            Event::MouseUp(e) => (PhonePointerPhase::Up, e.abs, e.time, e.button.contains(MouseButton::PRIMARY), 0.0),
            Event::Scroll(e) => (PhonePointerPhase::Scroll, e.abs, e.time, true, e.scroll.y),
            _ => return false,
        };
        self.phone_pointer_at(cx, phase, p, time, primary, scroll)
    }
    fn phone_pointer_at(&mut self, cx: &mut Cx, phase: PhonePointerPhase, p: Vec2d, time: f64, primary: bool, scroll: f64) -> bool {
        // The settings page takes every touch: a tap on a control acts, nothing else moves.
        // A swipe up from the bottom strip goes home, as from an app; a drag
        // elsewhere is no tap.
        if self.state_mut().phone.settings!=0 {
            if !primary {return true;}
            match phase {
                PhonePointerPhase::Down=>{
                    let phone=&mut self.state_mut().phone;
                    let bottom=phone.chrome.bottom_zone(phone.viewport,p);
                    phone.settings_press=Some((p,bottom));
                }
                PhonePointerPhase::Up=>{
                    let press=self.state_mut().phone.settings_press.take();
                    let (from,bottom)=press.unwrap_or((p,false));
                    if bottom && p.y<from.y-SETTINGS_SWIPE_HOME {
                        let phone=&mut self.state_mut().phone;
                        phone.settings=0;
                        phone.navigate(PhoneScreen::Home);
                    } else if (p-from).length()<=SETTINGS_TAP_SLOP {
                        let hit=self.desk(cx).borrow::<WmDesk>().and_then(|d|d.phone_hit(p));
                        if let Some(hit)=hit {self.phone_action(cx,hit);}
                    }
                    self.animate_phone(cx);
                    self.redraw_all(cx);
                }
                _=>{}
            }
            return true;
        }
        if self.state_mut().phone.gesture.is_none() {
            if let Some(hit) = self.phone_toolbar_hit(cx, p) {
                if phase == PhonePointerPhase::Down && primary { self.phone_action(cx, hit); }
                return true;
            }
        }
        let (hit,search_scroll_max)=self.desk(cx).borrow::<WmDesk>().map(|d|(d.phone_hit(p),d.phone_search_scroll_max())).unwrap_or_default();
        let phone=&self.state_mut().phone;
        let screen=phone.viewport;
        let bottom=phone.chrome.bottom_zone(screen,p);
        let edge=p.x<screen.pos.x+14.0 && phone.screen==PhoneScreen::App;
        match phase {
            PhonePointerPhase::Down=>{
                if !primary {return phone.screen!=PhoneScreen::App;}
                if !screen.contains(p) {return false;}
                if bottom || edge || hit.is_some() || phone.screen!=PhoneScreen::App {
                    let old=phone.screen;
                    if old==PhoneScreen::Drawer {self.state_mut().phone.drawer_fling=0.0;}
                    if old==PhoneScreen::Recents {self.state_mut().phone.cards.drag_begin();}
                    if matches!(old,PhoneScreen::Home|PhoneScreen::Drawer) && !bottom {self.state_mut().phone.library_drag_begin();}
                    self.state_mut().phone.gesture=Some(PhoneGesture::new(p,time,hit.clone(),bottom,edge,old));
                    self.state_mut().phone.last_interaction=time;
                    if bottom && old==PhoneScreen::App {
                        // Quickstep: the neighbours stay off to the sides
                        // until the lift pauses.
                        let phone=&mut self.state_mut().phone;
                        phone.lift_paused=false;phone.lift_slow=0;phone.lift_settle=None;
                        if phone.android {phone.neighbours=0.0;phone.neighbours_target=0.0;}
                    }
                    // Edit mode: a finger on an icon carries it at once.
                    if self.state_mut().phone.edit.active && !bottom {
                        if let Some(PhoneHit::App(id))=&hit {
                            if self.state_mut().phone.home.slot_of(id).is_some() {
                                self.begin_icon_drag(id,p);
                                if let Some(g)=self.state_mut().phone.gesture.as_mut() {g.long_pressed=true;}
                            }
                        }
                    }
                    // The frame clock runs while the finger is down: it is
                    // what times a long press.
                    self.animate_phone(cx);
                    return true;
                }
                false
            }
            PhonePointerPhase::Move=>{
                let phone=&mut self.state_mut().phone;
                let Some(g)=phone.gesture.as_mut() else{return phone.screen!=PhoneScreen::App;};
                let delta=p-g.start;let last=p-g.last;
                // The release speed is measured over the last 80 ms of the
                // path, by time, not per event.
                g.sample(p,time);g.last=p;g.track(p);
                phone.last_interaction=time;
                let android=self.state.as_ref().is_some_and(|s|s.style.target==desktop::DesktopStyle::Android);
                let phone=&mut self.state_mut().phone;
                let g=phone.gesture.as_mut().unwrap();
                if phone.edit.drag.is_some() {
                    // The carried icon follows the finger; the order changes
                    // under it as it crosses the others.
                    let slot=self.drop_slot_at(p);
                    self.state_mut().phone.drag_icon_to(p,slot);
                }else if g.bottom && delta.y < -(if android {crate::launcher_motion::QUICKSTEP_SLOP} else {8.0}) {
                    let from=g.screen;
                    let _=g;
                    // Android: the slop is taken off the travel, so the
                    // window does not jump when tracking starts.
                    let delta=if android {dvec2(delta.x,delta.y+crate::launcher_motion::QUICKSTEP_SLOP)} else {delta};
                    phone.bottom_drag(from,delta.y,screen.size.y);
                    if from==PhoneScreen::App {
                        phone.lift_follow(delta,screen);
                        // Quickstep's motion pause: after 36 dp up, two
                        // samples slower than 0.0285 dp/ms; un-paused only
                        // faster than 1.4 dp/ms. A click and the neighbours.
                        if android {
                            let speed=phone.gesture.as_ref().map_or(0.0,|g|g.release_velocity(time).length());
                            if !phone.lift_paused && -delta.y>=crate::mobile::LIFT_HOME_MIN {
                                phone.lift_slow=if speed<crate::mobile::LIFT_PAUSE_SPEED {phone.lift_slow+1} else {0};
                                if phone.lift_slow>=2 {
                                    phone.lift_paused=true;
                                    phone.neighbours_target=1.0;
                                    phone.haptics.push(crate::launcher_motion::Haptic::Click);
                                }
                            } else if phone.lift_paused && speed>=1400.0 {
                                phone.lift_paused=false;phone.lift_slow=0;
                                phone.neighbours_target=0.0;
                            }
                        }
                    }
                }else if g.screen==PhoneScreen::Drawer && (phone.search_focused || !phone.search_query.is_empty()) {
                    phone.search_scroll=(phone.search_scroll.min(search_scroll_max)-last.y).clamp(0.0,search_scroll_max);
                }else if g.screen==PhoneScreen::Recents {
                    // One axis per drag: sideways pages the cards, up
                    // dismisses the one under the finger. The travel before
                    // the axis was decided is not lost.
                    let undecided=g.pan.is_none();
                    match g.lock_axis(delta,true) {
                        Some(true)=>{
                            let width=crate::mobile::card_pitch(if android {desktop::DesktopStyle::Android}else{desktop::DesktopStyle::Ios},screen,phone.chrome);let count=phone.order.len();
                            phone.cards.drag_move(if undecided {delta.x}else{last.x},width,count);
                        }
                        Some(false)=>phone.dismiss_y=delta.y.min(0.0),
                        None=>{}
                    }
                }else if g.edge {phone.openness=(1.0-delta.x.max(0.0)/screen.size.x*0.6).clamp(0.4,1.0);}
                else if matches!(g.screen,PhoneScreen::Home|PhoneScreen::Drawer) && !g.bottom && !phone.edit.active {
                    // The home pages and the library pan with the finger:
                    // sideways on iOS (the page slides off as the library
                    // slides in), up on Android (its drawer is a sheet that
                    // stays under the finger over its whole travel). The
                    // axis is decided once, past the slop.
                    let undecided=g.pan.is_none();
                    if g.lock_axis(delta,!android)==Some(true) {
                        let d=if undecided {delta}else{last};
                        // All Apps rises 300 dp for the whole drag (linear).
                        if android {phone.drawer_drag_move(d.y,undecided);}
                        else {phone.library_drag_move(d.x,screen.size.x);}
                    }
                }
                self.animate_phone(cx);true
            }
            PhonePointerPhase::Up=>{
                let Some(mut g)=self.state_mut().phone.gesture.take() else{return self.state_mut().phone.screen!=PhoneScreen::App;};
                let delta=p-g.start;
                let last=p-g.last;
                if p!=g.last {g.sample(p,time);g.last=p;g.track(p);}
                let velocity=g.release_velocity(time);
                self.state_mut().phone.last_interaction=time;
                let android=self.state_mut().style.target==desktop::DesktopStyle::Android;
                if g.drawer_grid {
                    let phone=&mut self.state_mut().phone;
                    phone.scroll_drawer_by(-last.y);
                    phone.drawer_fling=-velocity.y;
                }else if self.state_mut().phone.edit.drag.is_some() {
                    // Dropped: the order already holds the icon's new slot;
                    // it eases down into it and the document is saved.
                    self.state_mut().phone.edit.drag=None;
                    self.save_home_order(cx);
                }else if self.state_mut().phone.edit.active && !g.committed && !g.long_pressed {
                    // A tap beside the icons, or on Done, leaves edit mode.
                    match g.hit.clone().filter(|h|Some(h)==hit.as_ref()) {
                        Some(PhoneHit::Done)|None=>self.state_mut().phone.leave_edit(),
                        Some(_)=>{}
                    }
                }else if g.bottom {
                    if delta.x.abs()>70.0 && delta.x.abs()>delta.y.abs()*1.5 {
                        let phone=&self.state_mut().phone;
                        if let Some(client)=phone.order.get(1).copied() {self.phone_action(cx,PhoneHit::Card(client));}
                    }else{
                        let android=self.state_mut().style.target==desktop::DesktopStyle::Android;
                        // Paused: the finger rested before lifting, or (Android,
                        // Quickstep's motion pause) it was all but still once it
                        // had travelled 36 dp.
                        let lifted=android && g.screen==PhoneScreen::App;
                        let held=if lifted {
                            self.state_mut().phone.lift_paused
                                || time-g.last_time>0.3 && delta.y<=-crate::mobile::LIFT_HOME_MIN
                        } else {time-g.last_time>crate::mobile::SWIPE_HOLD_SECS};
                        let target=crate::mobile::bottom_swipe_target(g.screen,android,delta,screen.size.y,time-g.time,held,velocity.y);
                        log!("wm: bottom swipe dy={:.0} dur={:.2}s held={} vy={:.0} -> {:?}",delta.y,time-g.time,held,velocity.y,target);
                        if lifted {
                            // Quickstep: home flies into the icon on springs,
                            // Recents settles with an overshoot, too short
                            // drops back into the app.
                            match target {
                                Some(PhoneHit::Home)=>{
                                    let client=self.state_mut().phone.client;
                                    let to=client.and_then(|c|{
                                        let state=self.state.as_ref()?;
                                        self.desk(cx).borrow::<WmDesk>().map(|d|d.phone_home_target(state,c))
                                    });
                                    if let Some((to,radius))=to {self.state_mut().phone.fly_home(to,radius,velocity);}
                                    self.phone_action(cx,PhoneHit::Home);
                                }
                                Some(PhoneHit::Recents)=>{
                                    self.state_mut().phone.settle_lift(true);
                                    self.phone_action(cx,PhoneHit::Recents);
                                }
                                _=>self.state_mut().phone.settle_lift(false),
                            }
                        } else {
                            self.phone_action(cx,target.unwrap_or(PhoneHit::Home));
                        }
                    }
                }else if g.edge && delta.x>70.0 {self.phone_action(cx,PhoneHit::Back);}
                else if g.screen==PhoneScreen::Recents && g.pan==Some(false) && {
                    // Thrown up far enough (a quarter of the card, at least
                    // 96 pt), or flicked up: the card goes.
                    let card=card_rect(screen,self.state_mut().phone.chrome,0.0,0.0);
                    delta.y < -(96.0f64).max(card.size.y*0.25) || (velocity.y < -900.0 && delta.y < -32.0)
                } {
                    if let Some(PhoneHit::Card(client))=g.hit {
                        self.state_mut().phone.haptics.push(crate::launcher_motion::Haptic::Tick);
                        self.request_close(cx,client);self.state_mut().phone.navigate(PhoneScreen::Recents);
                    }
                }else if !g.committed {
                    // Never past the slop: a tap. Once the finger travelled
                    // it was a drag to the end, whatever it came back to.
                    let tapped=g.hit.clone().filter(|h|Some(h)==hit.as_ref());
                    if let Some(PhoneHit::App(app))=&tapped {
                        // The zoom opens out of the icon that was drawn under the finger.
                        let origin=self.desk(cx).borrow::<WmDesk>().and_then(|d|d.phone_icon_at(g.start,app));
                        let in_drawer=self.state_mut().phone.screen==PhoneScreen::Drawer;
                        self.state_mut().phone.launch_from=origin.map(|r|(r,in_drawer));
                    }
                    if let Some(hit)=tapped {self.phone_action(cx,hit);}
                    // A tap beside the cards leaves the switcher, as on a phone.
                    else if g.screen==PhoneScreen::Recents && g.hit.is_none() {self.phone_action(cx,PhoneHit::Home);}
                }else if g.screen==PhoneScreen::Recents && g.pan==Some(true) {
                    // The cards flip to the nearest page, or one further on a flick.
                    let width=crate::mobile::card_pitch(self.state_mut().style.target,screen,self.state_mut().phone.chrome);
                    let count=self.state_mut().phone.order.len();
                    self.state_mut().phone.cards.drag_end(velocity.x,width,count,crate::mobile::CARD_FLICK_SPEED);
                }
                if self.state_mut().phone.pager.dragging() {
                    // The pages settle: the nearest, or one further on a flick.
                    let chrome=self.state_mut().phone.chrome;
                    let (v,extent,flick)=if android {(velocity.y,drawer_extent(screen,chrome),crate::mobile::DRAWER_FLICK_SPEED)}
                        else {(velocity.x,screen.size.x,crate::mobile::PAGE_FLICK_SPEED)};
                    let v=if g.pan==Some(true) {v} else {0.0};
                    if android {
                        let from_drawer=g.screen==PhoneScreen::Drawer;
                        self.state_mut().phone.all_apps_release(-v,from_drawer);
                    } else {
                        self.state_mut().phone.library_release(v,extent,flick);
                    }
                }
                // A card drag that never owned the sideways axis settles from rest.
                if self.state_mut().phone.cards.dragging() {
                    let count=self.state_mut().phone.order.len();
                    self.state_mut().phone.cards.cancel_drag(count);
                }
                self.state_mut().phone.dismiss_y=0.0;
                self.animate_phone(cx);true
            }
            PhonePointerPhase::Scroll if phone.screen==PhoneScreen::Recents=>{
                let p=&mut self.state_mut().phone;let count=p.order.len();p.cards.flip(scroll.signum() as i64,count);
                self.animate_phone(cx);true
            }
            PhonePointerPhase::Scroll if phone.searching()=>{
                let phone=&mut self.state_mut().phone;
                phone.search_scroll=(phone.search_scroll.min(search_scroll_max)+scroll).clamp(0.0,search_scroll_max);
                self.animate_phone(cx);true
            }
            PhonePointerPhase::Scroll if phone.android && phone.screen==PhoneScreen::Drawer && !phone.edit.active=>{
                let phone=&mut self.state_mut().phone;
                let before=phone.drawer_scroll;
                phone.drawer_fling=0.0;
                phone.scroll_drawer_by(scroll);
                if phone.drawer_scroll!=before {self.animate_phone(cx);}
                true
            }
            _=>self.state_mut().phone.screen!=PhoneScreen::App,
        }
    }
}
