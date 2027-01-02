//! Showing state on a panel and reading what was done to it, by widget id.
//!
//! [`WidgetUi::ui`] writes state: every setter skips a widget that already shows it, so a whole
//! panel can be re-asserted every frame. [`WidgetUi::clicks`] and its siblings answer with the
//! names of the controls that acted, for one `match` in place of a lookup per control.

use crate::{
    animator::Animate,
    button::{Button, ButtonAction},
    check_box::{CheckBox, CheckBoxAction, CheckState},
    drop_down::{DropDownAction, DropDownWidgetRefExt},
    makepad_draw::*,
    radio_button::{RadioButton, RadioButtonAction},
    slider::{SliderAction, SliderWidgetRefExt},
    text_input::TextInputAction,
    value_input::ValueInputWidgetRefExt,
    widget::*,
    widget_tree::CxWidgetExt,
};
use std::{
    cell::Cell,
    fmt::{Display, Write},
};

/// Where a widget is under another: `id!(x)`, or `ids!(a.b)` for a nested one.
pub trait WidgetPath {
    fn as_path(&self) -> &[LiveId];
}

impl WidgetPath for LiveId {
    #[inline]
    fn as_path(&self) -> &[LiveId] {
        std::slice::from_ref(self)
    }
}

impl WidgetPath for &[LiveId] {
    #[inline]
    fn as_path(&self) -> &[LiveId] {
        self
    }
}

impl<const N: usize> WidgetPath for &[LiveId; N] {
    #[inline]
    fn as_path(&self) -> &[LiveId] {
        self.as_slice()
    }
}

/// What a handler found in one batch of actions: nearly always nothing or one, held without
/// allocating. It borrows nothing, so the loop over it is free to use `self` and `cx`.
#[derive(Clone, Debug, PartialEq)]
pub enum ActionVec<T> {
    Empty,
    One(T),
    // Boxed: a `Vec` in place would make every empty answer three words longer.
    Many(Box<Vec<T>>),
}

const _: () = assert!(std::mem::size_of::<ActionVec<LiveId>>() <= 16);

impl<T> ActionVec<T> {
    pub fn push(&mut self, item: T) {
        *self = match std::mem::replace(self, Self::Empty) {
            Self::Empty => Self::One(item),
            Self::One(first) => Self::Many(Box::new(vec![first, item])),
            Self::Many(mut items) => {
                items.push(item);
                Self::Many(items)
            }
        };
    }

    pub fn as_slice(&self) -> &[T] {
        match self {
            Self::Empty => &[],
            Self::One(item) => std::slice::from_ref(item),
            Self::Many(items) => items,
        }
    }

    pub fn first(&self) -> Option<&T> {
        self.as_slice().first()
    }

    pub fn len(&self) -> usize {
        self.as_slice().len()
    }

    pub fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }
}

impl<T> IntoIterator for ActionVec<T> {
    type Item = T;
    type IntoIter = std::iter::Chain<std::option::IntoIter<T>, std::vec::IntoIter<T>>;

    fn into_iter(self) -> Self::IntoIter {
        let (one, many) = match self {
            Self::Empty => (None, Vec::new()),
            Self::One(item) => (Some(item), Vec::new()),
            Self::Many(items) => (None, *items),
        };
        one.into_iter().chain(many)
    }
}

/// One subtree of a panel while its state is shown: the context, and the widget its ids start
/// from. It borrows nothing of that widget, so the panel's owner stays free to use.
///
/// An id that names no widget, or one of another type, does nothing.
pub struct Ui<'a> {
    pub cx: &'a mut Cx,
    root: Option<WidgetRef>,
    uid: WidgetUid,
}

thread_local! {
    /// The buffer [`Ui::text`] formats into.
    static TEXT: Cell<String> = const { Cell::new(String::new()) };
}

/// A longer text's buffer is dropped rather than kept.
const TEXT_KEPT: usize = 4096;

impl Ui<'_> {
    /// The widget the ids start from: a list's row, say. Empty in the `Ui` of a widget's own
    /// `self.view`, which is at hand there.
    pub fn root(&self) -> WidgetRef {
        self.root.clone().unwrap_or_else(WidgetRef::empty)
    }

    /// The widget itself, for what has no method here.
    pub fn at(&self, path: impl WidgetPath) -> WidgetRef {
        self.cx.widget_tree().find_within(self.uid, path.as_path())
    }

    /// The same for the widgets inside this one, whose ids may repeat elsewhere on the panel.
    pub fn within(&mut self, path: impl WidgetPath) -> Ui<'_> {
        self.at(path).ui(self.cx)
    }

    /// Shows a value as text; `format_args!` spares the `String` a `format!` makes.
    ///
    /// A [`crate::TextInput`] forgets its undo history here: set one that is being edited only
    /// when its value changed.
    pub fn text(&mut self, path: impl WidgetPath, value: impl Display) -> &mut Self {
        self.set_text(path.as_path(), &value);
        self
    }

    /// Shows the widget with this text, or hides it for `None`.
    pub fn text_or_hide(&mut self, path: impl WidgetPath, value: Option<impl Display>) -> &mut Self {
        let path = path.as_path();
        if let Some(value) = &value {
            self.set_text(path, value);
        }
        self.show(path, value.is_some())
    }

    fn set_text(&mut self, path: &[LiveId], value: &dyn Display) {
        let widget = self.at(path);
        // Taken, not borrowed: formatting or the widget may come back here for another text.
        let mut text = TEXT.take();
        text.clear();
        let _ = write!(text, "{value}");
        widget.set_text(self.cx, &text);
        if text.capacity() <= TEXT_KEPT {
            TEXT.set(text);
        }
    }

    pub fn show(&mut self, path: impl WidgetPath, on: bool) -> &mut Self {
        self.at(path).set_visible(self.cx, on);
        self
    }

    pub fn enable(&mut self, path: impl WidgetPath, on: bool) -> &mut Self {
        self.at(path).set_disabled(self.cx, !on);
        self
    }

    /// Shows a button, radio button or check box on or off.
    pub fn active(&mut self, path: impl WidgetPath, on: bool) -> &mut Self {
        self.set_active(path.as_path(), on);
        self
    }

    fn set_active(&mut self, path: &[LiveId], on: bool) {
        let widget = self.at(path);
        if let Some(mut button) = widget.borrow_mut::<Button>() {
            button.set_active(self.cx, on);
        } else if let Some(mut radio) = widget.borrow_mut::<RadioButton>() {
            if radio.active(self.cx) != on {
                radio.set_active(self.cx, on, Animate::No);
            }
        } else if let Some(mut check) = widget.borrow_mut::<CheckBox>() {
            let state = if on { CheckState::On } else { CheckState::Off };
            if check.state(self.cx) != state {
                check.set_state(self.cx, state, Animate::No);
            }
        };
    }

    /// Shows the control beside `now` on and the table's others off.
    pub fn choose<P: WidgetPath, T: PartialEq>(&mut self, table: &[(P, T)], now: Option<T>) -> &mut Self {
        for (path, choice) in table {
            self.set_active(path.as_path(), now.as_ref() == Some(choice));
        }
        self
    }

    /// Sets a slider or value input.
    pub fn value(&mut self, path: impl WidgetPath, value: f64) -> &mut Self {
        let widget = self.at(path);
        widget.as_slider().set_value(self.cx, value);
        widget.as_value_input().set_value(self.cx, value);
        self
    }

    /// Picks a drop-down's item. Its `labels` come first: the pick is held to the list it has.
    pub fn selected(&mut self, path: impl WidgetPath, item: usize) -> &mut Self {
        self.at(path).as_drop_down().set_selected_item(self.cx, item);
        self
    }

    /// Sets a drop-down's list.
    pub fn labels(&mut self, path: impl WidgetPath, labels: &[&str]) -> &mut Self {
        self.at(path).as_drop_down().set_labels_slice(self.cx, labels);
        self
    }
}

/// The value beside `id`, for a click on one of the controls [`Ui::choose`] shows.
pub fn choice_of<T: Copy>(table: &[(LiveId, T)], id: LiveId) -> Option<T> {
    table.iter().find(|(name, _)| *name == id).map(|(_, value)| *value)
}

/// What a panel's state is shown on and its controls are read from: a [`WidgetRef`], or a
/// widget's own `self.view` from inside its methods.
pub trait WidgetUi {
    #[doc(hidden)]
    fn ui_root(&self) -> (Option<WidgetRef>, WidgetUid);

    /// Tells the tree this widget's children as they are now.
    #[doc(hidden)]
    fn ui_refresh(&self, cx: &Cx);

    /// This widget's subtree, for showing state on it.
    fn ui<'a>(&self, cx: &'a mut Cx) -> Ui<'a> {
        self.ui_refresh(cx);
        let (root, uid) = self.ui_root();
        Ui { cx, root, uid }
    }

    /// The buttons and radio buttons clicked inside this widget, by name.
    ///
    /// A name stands for the widget a lookup of it from here finds. Where several share one, call
    /// this on a widget that holds only the one meant; the others go unreported. Rows of a list
    /// are its own, see `PortalListRef::row_clicks`.
    fn clicks(&self, cx: &Cx, actions: &Actions) -> ActionVec<LiveId> {
        named_actions(self, cx, actions, picked_click, |name, ()| name)
    }

    /// The check boxes changed inside this widget and what each now says; see [`Self::clicks`].
    fn checks(&self, cx: &Cx, actions: &Actions) -> ActionVec<(LiveId, bool)> {
        named_actions(self, cx, actions, picked_check, |name, on| (name, on))
    }

    /// The sliders moved inside this widget and their values, as `SliderRef::slided` reports
    /// them; see [`Self::clicks`].
    fn sliders(&self, cx: &Cx, actions: &Actions) -> ActionVec<(LiveId, f64)> {
        named_actions(self, cx, actions, picked_slide, |name, value| (name, value))
    }

    /// The drop-downs changed inside this widget and the item each picked; see [`Self::clicks`].
    fn dropdowns(&self, cx: &Cx, actions: &Actions) -> ActionVec<(LiveId, usize)> {
        named_actions(self, cx, actions, picked_item, |name, item| (name, item))
    }

    /// The text inputs edited inside this widget and their text; see [`Self::clicks`].
    fn text_changes<'a>(&self, cx: &Cx, actions: &'a Actions) -> ActionVec<(LiveId, &'a str)> {
        text_actions(self, cx, actions, |action| match action {
            TextInputAction::Changed(text) => Some(text),
            _ => None,
        })
    }

    /// The text inputs Return was pressed in and their text; see [`Self::clicks`].
    fn text_returns<'a>(&self, cx: &Cx, actions: &'a Actions) -> ActionVec<(LiveId, &'a str)> {
        text_actions(self, cx, actions, |action| match action {
            TextInputAction::Returned(text, _) => Some(text),
            _ => None,
        })
    }
}

impl WidgetUi for WidgetRef {
    fn ui_root(&self) -> (Option<WidgetRef>, WidgetUid) {
        (Some(self.clone()), self.widget_uid())
    }

    fn ui_refresh(&self, cx: &Cx) {
        self.refresh_tree(cx);
    }
}

impl<T: Widget> WidgetUi for T {
    fn ui_root(&self) -> (Option<WidgetRef>, WidgetUid) {
        (None, self.widget_uid())
    }

    fn ui_refresh(&self, cx: &Cx) {
        cx.widget_tree().refresh_from_borrowed(self.widget_uid(), |visit| self.children(visit));
    }
}

fn named_actions<T, R>(
    root: &(impl WidgetUi + ?Sized),
    cx: &Cx,
    actions: &Actions,
    pick: fn(&WidgetAction) -> Option<T>,
    found: fn(LiveId, T) -> R,
) -> ActionVec<R> {
    first_actions(actions, pick, |action, value| {
        Some(found(owned_action_name(root, cx, action.widget_uid)?, value))
    })
}

/// As `TextInputRef::changed` and `returned` do, this looks past an input's other actions
/// for the first that `pick` takes.
fn text_actions<'a>(
    root: &(impl WidgetUi + ?Sized),
    cx: &Cx,
    actions: &'a Actions,
    pick: fn(&'a TextInputAction) -> Option<&'a str>,
) -> ActionVec<(LiveId, &'a str)> {
    let mut found = ActionVec::Empty;
    for action in actions.iter().filter_map(|action| action.as_widget_action()) {
        let Some(text) = action.action.downcast_ref().and_then(pick) else { continue };
        let Some(name) = owned_action_name(root, cx, action.widget_uid) else { continue };
        if !found.as_slice().iter().any(|(seen, _)| *seen == name) {
            found.push((name, text));
        }
    }
    found
}

/// The name `uid` goes by under `root`, if looking that name up from there finds it.
///
/// This is a security boundary. A guest names its widgets as it likes, so a name alone would
/// let one inside a Splash press the host's buttons. The lookup stops at a guest's body, and
/// a body asked for directly names nothing.
pub(crate) fn owned_action_name(root: &(impl WidgetUi + ?Sized), cx: &Cx, uid: WidgetUid) -> Option<LiveId> {
    let tree = cx.widget_tree();
    let (_, root_uid) = root.ui_root();
    if tree.is_isolate_root(root_uid) {
        return None;
    }
    root.ui_refresh(cx);
    let name = tree.name_of(uid).or_else(|| {
        // The tree learns names as lookups pass them, and nothing has looked here yet.
        tree.find_within_unchecked(root_uid, &[id!(no_widget_has_this_name)]);
        tree.name_of(uid)
    })?;
    (tree.find_within_unchecked(root_uid, &[name]).widget_uid() == uid).then_some(name)
}

/// What `pick` reads from these actions and `found` accepts. Only a widget's first action of the
/// batch counts, as in `ButtonRef::clicked` and `SliderRef::slided`.
pub(crate) fn first_actions<T, R>(
    actions: &Actions,
    pick: fn(&WidgetAction) -> Option<T>,
    mut found: impl FnMut(&WidgetAction, T) -> Option<R>,
) -> ActionVec<R> {
    let mut all = ActionVec::Empty;
    for action in actions.iter().filter_map(|action| action.as_widget_action()) {
        let Some(value) = pick(action) else { continue };
        if !actions.find_widget_action(action.widget_uid).is_some_and(|first| std::ptr::eq(first, action)) {
            continue;
        }
        if let Some(item) = found(action, value) {
            all.push(item);
        }
    }
    all
}

pub(crate) fn picked_click(action: &WidgetAction) -> Option<()> {
    let action = &action.action;
    let button = matches!(action.downcast_ref(), Some(ButtonAction::Clicked(_)));
    (button || matches!(action.downcast_ref(), Some(RadioButtonAction::Clicked))).then_some(())
}

pub(crate) fn picked_check(action: &WidgetAction) -> Option<bool> {
    match action.action.downcast_ref()? {
        CheckBoxAction::Change(on) => Some(*on),
        CheckBoxAction::None => None,
    }
}

pub(crate) fn picked_slide(action: &WidgetAction) -> Option<f64> {
    match action.action.downcast_ref()? {
        SliderAction::Slide(value) | SliderAction::TextSlide(value) | SliderAction::Reset(value) => Some(*value),
        _ => None,
    }
}

pub(crate) fn picked_item(action: &WidgetAction) -> Option<usize> {
    match action.action.downcast_ref()? {
        DropDownAction::Select(item) => Some(*item),
        DropDownAction::None => None,
    }
}

#[cfg(test)]
#[path = "ui_tests.rs"]
mod tests;
