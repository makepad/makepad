//! The six hardware pages share one list. Each page is a pure function from
//! the window manager's [`HardwareStatus`] to cards of rows; this module
//! draws the rows and reads them back. A card is as many rows as the machine
//! has things, so each row draws its own slice of the card's frame.

use super::{ai_privacy, displays, general_update, network_bt, sound, storage_jit, Model, Out, Pane};
use makepad_wm_api::os_settings::*;
use makepad_widgets::*;

pub const GREEN: u32 = 0x30b158;
pub const BLUE: u32 = 0x0a84ff;
pub const ORANGE: u32 = 0xff9500;
pub const GRAY: u32 = 0x8e8e93;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Knob {
    Brightness,
    Warmth,
    OutputVolume,
    InputVolume,
    AlertVolume,
}

impl Knob {
    pub fn action(self, value: u32) -> HardwareAction {
        match self {
            Knob::Brightness => HardwareAction::SetBrightness(value),
            Knob::Warmth => HardwareAction::SetNightWarmth(value),
            Knob::OutputVolume => HardwareAction::SetOutputVolume(value),
            Knob::InputVolume => HardwareAction::SetInputVolume(value),
            Knob::AlertVolume => HardwareAction::SetAlertVolume(value),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Switch {
    NightLight,
    OutputMute,
    InputMute,
    Wifi,
    Bluetooth,
    DeskLink,
    /// A saved setting, not a piece of hardware.
    AutoUpdate,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Press {
    Send(HardwareAction),
    /// Asks for a second press first.
    Ask(HardwareAction),
    /// Drops the question.
    Back,
    /// Shows one crash report in full, or none.
    Show(Option<usize>),
    Copy(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Control {
    None,
    Switch(Switch, bool),
    Slider(Knob, u32),
    Choice { labels: Vec<String>, selected: usize, actions: Vec<HardwareAction> },
    Buttons(Vec<(&'static str, Press)>),
    /// 0 to 1.
    Progress(f64),
    /// A passphrase field and its button, which unlocks the vault or sets it up. The words
    /// typed stay in this window until the desktop it is part of takes them.
    Passphrase(&'static str),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub title: String,
    pub note: String,
    pub pill: Option<(String, u32)>,
    pub control: Control,
}

impl Row {
    pub fn new(title: impl Into<String>) -> Self {
        Row { title: title.into(), note: String::new(), pill: None, control: Control::None }
    }

    pub fn note(mut self, note: impl Into<String>) -> Self {
        self.note = note.into();
        self
    }

    pub fn pill(mut self, text: impl Into<String>, color: u32) -> Self {
        self.pill = Some((text.into(), color));
        self
    }

    pub fn control(mut self, control: Control) -> Self {
        self.control = control;
        self
    }

    pub fn buttons(self, buttons: Vec<(&'static str, Press)>) -> Self {
        self.control(Control::Buttons(buttons))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Card {
    /// The name the search index uses.
    pub id: &'static str,
    pub heading: &'static str,
    pub rows: Vec<Row>,
}

impl Card {
    pub fn new(id: &'static str, heading: &'static str, rows: Vec<Row>) -> Self {
        Card { id, heading, rows }
    }
}

/// One entry of the list.
#[derive(Clone, Debug, PartialEq)]
pub enum Item {
    Heading(&'static str),
    Note(String),
    Row { row: Row, first: bool, last: bool },
}

pub fn is_hardware(pane: Pane) -> bool {
    matches!(pane, Pane::Displays | Pane::Sound | Pane::Network | Pane::Storage | Pane::Privacy | Pane::General)
}

/// The cards of a hardware page as `state` shows them; none until the desktop has reported.
pub fn cards(pane: Pane, model: &Model, state: &PageState) -> Vec<Card> {
    let Some(status) = &model.hardware else { return Vec::new() };
    match pane {
        Pane::Displays => displays::cards(status),
        Pane::Sound => sound::cards(status),
        Pane::Network => network_bt::cards(status),
        Pane::Storage => storage_jit::cards(status),
        Pane::Privacy => ai_privacy::cards(status),
        Pane::General => general_update::cards(status, model.settings.updates.check_automatically, state.confirm.as_ref(), state.crash, state.now),
        _ => Vec::new(),
    }
}

/// The page's list. `only` is what a search narrows it to; empty shows all.
pub fn items(pane: Pane, model: &Model, state: &PageState, only: &[&str]) -> Vec<Item> {
    let mut items = Vec::new();
    match &model.hardware {
        None if model.connected => items.push(Item::Note("This desktop has not reported its hardware.".into())),
        None => items.push(Item::Note("Waiting for the desktop\u{2026}".into())),
        Some(status) if !status.message.is_empty() => items.push(Item::Note(status.message.clone())),
        Some(_) => {}
    }
    for card in cards(pane, model, state) {
        if !only.is_empty() && !only.contains(&card.id) {
            continue;
        }
        items.push(Item::Heading(card.heading));
        let count = card.rows.len();
        for (at, row) in card.rows.into_iter().enumerate() {
            items.push(Item::Row { row, first: at == 0, last: at + 1 == count });
        }
    }
    items
}

/// Shows a change before the desktop's answer, so a control does not jump back.
fn apply_locally(status: &mut HardwareStatus, action: &HardwareAction) {
    let display = status.display.as_mut();
    let audio = status.audio.as_mut();
    match *action {
        HardwareAction::SetTimeZone(ref zone) => status.time_zone = Some(zone.clone()),
        HardwareAction::SetBrightness(v) => display.into_iter().for_each(|d| d.brightness_pct = Some(v)),
        HardwareAction::SetNightWarmth(v) => display.into_iter().for_each(|d| d.night_warmth_pct = Some(v)),
        HardwareAction::SetNightLight(on) => display.into_iter().for_each(|d| d.night_light = Some(on)),
        HardwareAction::SetOutputVolume(v) => audio.into_iter().for_each(|a| a.output_volume = Some(v)),
        HardwareAction::SetInputVolume(v) => audio.into_iter().for_each(|a| a.input_volume = Some(v)),
        HardwareAction::SetAlertVolume(v) => audio.into_iter().for_each(|a| a.alert_volume = Some(v)),
        HardwareAction::SetOutputMuted(on) => audio.into_iter().for_each(|a| a.output_muted = Some(on)),
        HardwareAction::SetInputMuted(on) => audio.into_iter().for_each(|a| a.input_muted = Some(on)),
        HardwareAction::SetWifi(on) => status.network.iter_mut().for_each(|n| n.wifi_on = Some(on)),
        HardwareAction::SetBluetooth(on) => status.bluetooth.iter_mut().for_each(|b| b.on = on),
        HardwareAction::SetDeskLink(on) => status.desk_link.iter_mut().for_each(|d| d.enabled = on),
        _ => {}
    }
}

/// What a switch turned `on` asks for.
pub fn switched(model: &mut Model, switch: Switch, on: bool) -> Out {
    let action = match switch {
        Switch::NightLight => HardwareAction::SetNightLight(on),
        Switch::OutputMute => HardwareAction::SetOutputMuted(on),
        Switch::InputMute => HardwareAction::SetInputMuted(on),
        Switch::Wifi => HardwareAction::SetWifi(on),
        Switch::Bluetooth => HardwareAction::SetBluetooth(on),
        Switch::DeskLink => HardwareAction::SetDeskLink(on),
        Switch::AutoUpdate => {
            model.settings.updates.check_automatically = on;
            return Out::Command(OsSettingsCommand::Patch(OsSettingsPatch {
                updates: Some(model.settings.updates.clone()),
                ..Default::default()
            }));
        }
    };
    set(model, action)
}

/// Asks for `action` and shows what it changes at once.
pub fn set(model: &mut Model, action: HardwareAction) -> Out {
    if let Some(status) = &mut model.hardware {
        apply_locally(status, &action);
    }
    Out::Hardware(action)
}

/// What the page keeps between snapshots.
#[derive(Default)]
pub struct PageState {
    /// The action waiting for its second press.
    pub confirm: Option<HardwareAction>,
    /// The crash report shown in full.
    pub crash: Option<usize>,
    /// When the page is drawn, in seconds since 1970: what its clocks show.
    pub now: i64,
    /// The slider being dragged; snapshots leave it alone.
    sliding: Option<Knob>,
    /// The list as last drawn: an action is read against this.
    items: Vec<Item>,
    /// The vault's passphrase from its field, until the desktop takes it.
    passphrase: Option<String>,
}

impl PageState {
    /// The passphrase typed for the vault, once: the desktop takes it from here when the
    /// window asks it to unlock (`HardwareAction::UnlockVault`), so it is never sent.
    pub fn take_passphrase(&mut self) -> Option<String> {
        self.passphrase.take()
    }

    /// Forgets a passphrase no desktop took, its bytes cleared.
    pub fn forget_passphrase(&mut self) {
        if let Some(passphrase) = self.passphrase.take() {
            let mut bytes = passphrase.into_bytes();
            bytes.iter_mut().for_each(|b| *b = 0);
            std::hint::black_box(&bytes);
        }
    }
}

const BUTTONS: [&[LiveId]; 4] = [ids!(b0), ids!(b1), ids!(b2), ids!(b3)];

/// Fills the page's list.
pub fn draw_list(cx: &mut Cx2d, scope: &mut Scope, list: &mut PortalList, pane: Pane, model: &Model, only: &[&str], state: &mut PageState) {
    state.now = Cx::time_now() as i64;
    state.items = items(pane, model, state, only);
    list.set_item_range(cx, 0, state.items.len());
    while let Some(at) = list.next_visible_item(cx) {
        let Some(entry) = state.items.get(at) else { continue };
        let item = match entry {
            Item::Heading(text) => {
                let item = list.item(cx, at, id!(HeadingRow));
                item.label(cx, ids!(text)).set_text(cx, text);
                item
            }
            Item::Note(text) => {
                let item = list.item(cx, at, id!(NoteRow));
                item.label(cx, ids!(text)).set_text(cx, text);
                item
            }
            Item::Row { row, first, last } => {
                let template = match row.control {
                    Control::None => id!(PlainRow),
                    Control::Switch(..) => id!(ToggleRow),
                    Control::Slider(..) => id!(SliderRow),
                    Control::Choice { .. } => id!(ChoiceRow),
                    Control::Buttons(_) => id!(ButtonsRow),
                    Control::Progress(_) => id!(ProgressRow),
                    Control::Passphrase(_) => id!(PassphraseRow),
                };
                let item = list.item(cx, at, template);
                if let Some(mut slice) = item.widget(cx, ids!(slice)).borrow_mut::<View>() {
                    slice.draw_bg.draw_vars.set_dyn_instance(cx, id!(first), &[*first as u8 as f32]);
                    slice.draw_bg.draw_vars.set_dyn_instance(cx, id!(last), &[*last as u8 as f32]);
                    let joined = matches!(row.control, Control::Progress(_));
                    slice.draw_bg.draw_vars.set_dyn_instance(cx, id!(joined), &[joined as u8 as f32]);
                }
                item.label(cx, ids!(title)).set_text(cx, &row.title);
                item.widget(cx, ids!(note)).set_visible(cx, !row.note.is_empty());
                item.label(cx, ids!(note)).set_text(cx, &row.note);
                item.widget(cx, ids!(badge)).set_visible(cx, row.pill.is_some());
                if let Some(mut pills) = item.widget(cx, ids!(badge)).borrow_mut::<super::printers::Pills>() {
                    pills.set_pills(row.pill.iter().cloned().collect());
                }
                match &row.control {
                    Control::None => {}
                    Control::Switch(_, on) => item.check_box(cx, ids!(toggle)).set_active(cx, *on, Animate::No),
                    Control::Slider(knob, value) => {
                        if state.sliding != Some(*knob) {
                            item.slider(cx, ids!(slider)).set_value(cx, *value as f64);
                        }
                    }
                    Control::Choice { labels, selected, .. } => {
                        let choice = item.drop_down(cx, ids!(choice));
                        choice.set_labels(cx, labels.clone());
                        choice.set_selected_item(cx, *selected);
                    }
                    Control::Buttons(buttons) => {
                        for (slot, id) in BUTTONS.iter().enumerate() {
                            let button = item.button(cx, id);
                            button.set_visible(cx, slot < buttons.len());
                            if let Some((label, _)) = buttons.get(slot) {
                                button.set_text(cx, label);
                            }
                        }
                    }
                    Control::Progress(fraction) => {
                        if let Some(mut bar) = item.widget(cx, ids!(bar)).borrow_mut::<View>() {
                            bar.draw_bg.draw_vars.set_dyn_instance(cx, id!(fraction), &[fraction.clamp(0.0, 1.0) as f32]);
                        }
                    }
                    Control::Passphrase(verb) => item.button(cx, ids!(submit)).set_text(cx, verb),
                }
                item
            }
        };
        item.draw_all(cx, scope);
    }
}

pub fn actions(view: &View, cx: &mut Cx, actions: &Actions, model: &mut Model, state: &mut PageState) -> Vec<Out> {
    let mut out = Vec::new();
    let list = view.portal_list(cx, ids!(hardware_list));
    for (at, item) in list.items_with_actions(actions).iter() {
        let Some(Item::Row { row, .. }) = state.items.get(*at).cloned() else { continue };
        match row.control {
            Control::None | Control::Progress(_) => {}
            Control::Switch(switch, _) => {
                if let Some(on) = item.check_box(cx, ids!(toggle)).changed(actions) {
                    out.push(switched(model, switch, on));
                }
            }
            Control::Slider(knob, _) => {
                let slider = item.slider(cx, ids!(slider));
                if slider.start_slide(actions) {
                    state.sliding = Some(knob);
                }
                if let Some(value) = slider.end_slide(actions) {
                    state.sliding = None;
                    out.push(set(model, knob.action(value.round().max(0.0) as u32)));
                }
            }
            Control::Choice { actions: choices, .. } => {
                if let Some(action) = item.drop_down(cx, ids!(choice)).changed(actions).and_then(|i| choices.get(i)) {
                    out.push(set(model, action.clone()));
                }
            }
            Control::Buttons(buttons) => {
                for (id, (_, press)) in BUTTONS.iter().zip(buttons) {
                    if !item.button(cx, id).clicked(actions) {
                        continue;
                    }
                    match press {
                        Press::Send(action) => {
                            state.confirm = None;
                            out.push(Out::Hardware(action));
                        }
                        Press::Ask(action) => state.confirm = Some(action),
                        Press::Back => state.confirm = None,
                        Press::Show(at) => state.crash = at,
                        Press::Copy(text) => cx.copy_to_clipboard(&text),
                    }
                    view.widget(cx, ids!(hardware_list)).redraw(cx);
                }
            }
            Control::Passphrase(_) => {
                let field = item.text_input(cx, ids!(passphrase));
                if !(item.button(cx, ids!(submit)).clicked(actions) || field.returned(actions).is_some()) {
                    continue;
                }
                let typed = field.text();
                field.set_text(cx, "");
                if !typed.is_empty() {
                    state.forget_passphrase();
                    state.passphrase = Some(typed);
                    out.push(Out::Hardware(HardwareAction::UnlockVault));
                }
            }
        }
    }
    out
}

script_mod! {
    use mod.prelude.widgets.*
    use mod.widgets.*

    // one row's slice of a card: the frame is closed only at its ends
    let CardSlice = View{
        width: Fill height: Fit
        flow: Down
        show_bg: true
        draw_bg +: {
            first: instance(0.0)
            last: instance(0.0)
            // a bar belongs to the row above it: no rule between them
            joined: instance(0.0)
            color: theme.color_surface_container_low
            edge: uniform(theme.color_outline_variant)
            pixel: fn(){
                let sdf = Sdf2d.viewport(self.pos * self.rect_size)
                let top = mix(-24.0, 0.5, self.first)
                let bottom = mix(self.rect_size.y + 24.0, self.rect_size.y - 0.5, self.last)
                sdf.box(0.5, top, self.rect_size.x - 1.0, bottom - top, 10.0)
                sdf.fill_keep(self.color)
                sdf.stroke(self.edge, 0.75)
                if self.first < 0.5 && self.joined < 0.5 {
                    sdf.rect(14.0, 0.0, self.rect_size.x - 28.0, 1.5)
                    sdf.fill(self.edge)
                }
                return sdf.result
            }
        }
    }

    let Item = View{
        width: Fill height: Fit
        flow: Down
        // the right side keeps clear of the scroll bar
        padding: Inset{right: 14}
    }

    // the words of a row, and its badge
    let Words = View{
        width: Fill height: Fit
        flow: Down spacing: 2
        title := SettingsText{}
        note := SettingsNote{}
    }
    let Line = SettingsRow{
        words := Words{}
        badge := Pills{width: 108}
    }

    mod.widgets.HardwareList = PortalList{
        width: Fill height: Fill
        HeadingRow := Item{
            padding: Inset{right: 14 bottom: 4 top: 4}
            text := SettingsHeading{}
        }
        NoteRow := Item{
            padding: Inset{left: 4 right: 18 bottom: 6}
            text := SettingsNote{}
        }
        PlainRow := Item{
            slice := CardSlice{line := Line{}}
        }
        ToggleRow := Item{
            slice := CardSlice{line := Line{
                toggle := Toggle{text: "" width: 40 margin: 0}
            }}
        }
        SliderRow := Item{
            slice := CardSlice{line := Line{
                slider := Slider{width: 220 min: 0.0 max: 100.0 step: 1.0 precision: 0 unit: "%" text: ""}
            }}
        }
        ChoiceRow := Item{
            slice := CardSlice{line := Line{
                choice := DropDown{width: 200 popup_menu +: {width: 200} labels: [""]}
            }}
        }
        ButtonsRow := Item{
            slice := CardSlice{
                line := Line{}
                View{
                    width: Fill height: Fit
                    flow: Right{wrap: true} spacing: 8
                    padding: Inset{left: 14 right: 14 bottom: 8}
                    b0 := Button{}
                    b1 := ButtonFlat{}
                    b2 := ButtonFlat{}
                    b3 := ButtonFlat{}
                }
            }
        }
        PassphraseRow := Item{
            slice := CardSlice{
                line := Line{}
                View{
                    width: Fill height: Fit
                    flow: Right spacing: 8
                    align: Align{y: 0.5}
                    padding: Inset{left: 14 right: 14 bottom: 8}
                    passphrase := TextInput{width: Fill is_password: true empty_text: "Passphrase"}
                    submit := Button{}
                }
            }
        }
        ProgressRow := Item{
            slice := CardSlice{
                View{
                    width: Fill height: Fit
                    padding: Inset{left: 14 right: 14 bottom: 10}
                    bar := View{
                        width: Fill height: 6
                        show_bg: true
                        draw_bg +: {
                            fraction: instance(0.0)
                            color: theme.color_primary
                            track: uniform(theme.color_surface_container_high)
                            pixel: fn(){
                                let sdf = Sdf2d.viewport(self.pos * self.rect_size)
                                sdf.box(0.0, 0.0, self.rect_size.x, self.rect_size.y, 1.5)
                                sdf.fill(self.track)
                                if self.fraction > 0.0 {
                                    sdf.box(0.0, 0.0, max(self.rect_size.x * self.fraction, self.rect_size.y), self.rect_size.y, 1.5)
                                    sdf.fill(self.color)
                                }
                                return sdf.result
                            }
                        }
                    }
                }
            }
        }
    }
}
