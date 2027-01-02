use crate::app_open::AppOpenPosted;
use crate::cx::Cx;
use crate::event::{AppOpenSource, Event};
#[cfg(not(target_arch = "wasm32"))]
use crate::file_dialogs::{load_virtual_files_action, FileDialogAction, FileDialogLoadAction};
use crate::thread::SignalToUI;
use std::any::TypeId;
use std::fmt;
use crate::makepad_network::mpsc::Sender;
use std::fmt::Debug;

use std::sync::{Mutex};

/// Where [`Cx::post_action`] puts an action: the live `Cx`'s channel, or until the process's
/// first `Cx` exists a queue that `Cx` takes over.
pub(crate) enum ActionSink {
    Early(Vec<ActionSend>),
    Live(Sender<ActionSend>),
}

pub(crate) static ACTION_SINK: Mutex<ActionSink> = Mutex::new(ActionSink::Early(Vec::new()));

impl ActionSink {
    /// A new `Cx`'s channel becomes the sink; what was posted before the first `Cx` goes into
    /// it first, in order.
    pub(crate) fn install(&mut self, sender: Sender<ActionSend>) {
        if let ActionSink::Early(early) = self {
            for action in early.drain(..) {
                let _ = sender.send(action);
            }
        }
        *self = ActionSink::Live(sender);
    }

    /// Queues `action`, or sends it to the live `Cx`: true when the `Cx` has it to handle (`send`
    /// fails once the `Cx`'s receiver has been dropped at shutdown).
    fn post(&mut self, action: ActionSend) -> bool {
        match self {
            ActionSink::Early(early) => {
                early.push(action);
                false
            }
            ActionSink::Live(sender) => sender.send(action).is_ok(),
        }
    }
}

pub trait ActionTrait: 'static {
    fn debug_fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
    fn ref_cast_type_id(&self) -> TypeId
    where
        Self: 'static,
    {
        TypeId::of::<Self>()
    }
}

impl<T: 'static + Debug + ?Sized> ActionTrait for T {
    fn debug_fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.fmt(f)
    }
}

impl dyn ActionTrait {
    pub fn is<T: ActionTrait + 'static>(&self) -> bool {
        let t = TypeId::of::<T>();
        let concrete = self.ref_cast_type_id();
        t == concrete
    }
    pub fn downcast_ref<T: ActionTrait + 'static>(&self) -> Option<&T> {
        if self.is::<T>() {
            Some(unsafe { &*(self as *const dyn ActionTrait as *const T) })
        } else {
            None
        }
    }
    pub fn downcast_mut<T: ActionTrait + 'static>(&mut self) -> Option<&mut T> {
        if self.is::<T>() {
            Some(unsafe { &mut *(self as *const dyn ActionTrait as *mut T) })
        } else {
            None
        }
    }
}

impl Debug for dyn ActionTrait {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.debug_fmt(f)
    }
}
pub type ActionSend = Box<dyn ActionTrait + Send>;
pub type Action = Box<dyn ActionTrait>;
pub type ActionsBuf = Vec<Action>;
pub type Actions = [Action];

pub trait ActionDefaultRef {
    fn default_ref() -> &'static Self;
}

pub trait ActionCast<T> {
    fn cast(&self) -> T;
}

pub trait ActionCastRef<T> {
    fn cast_ref(&self) -> &T;
}

impl<T: ActionTrait + Default + Clone> ActionCast<T> for Box<dyn ActionTrait> {
    fn cast(&self) -> T {
        if let Some(item) = (*self).downcast_ref::<T>() {
            item.clone()
        } else {
            T::default()
        }
    }
}

impl<T: ActionTrait + ActionDefaultRef> ActionCastRef<T> for Box<dyn ActionTrait> {
    fn cast_ref(&self) -> &T {
        if let Some(item) = (*self).downcast_ref::<T>() {
            item
        } else {
            T::default_ref()
        }
    }
}

impl<T: ActionTrait + ActionDefaultRef> ActionCastRef<T>
    for Option<std::sync::Arc<dyn ActionTrait>>
{
    fn cast_ref(&self) -> &T {
        if let Some(item) = self {
            if let Some(item) = item.downcast_ref::<T>() {
                return item;
            }
        }
        T::default_ref()
    }
}

impl Cx {
    /// Event-loop pump: actions posted from other threads wait for `Event::Startup` (which a
    /// background launch holds back); its delivery signals the actions then.
    pub(crate) fn pump_action_receiver_if_started(&mut self) {
        if self.started {
            self.handle_action_receiver();
        }
    }

    pub fn handle_action_receiver(&mut self) {
        let mut app_opens = Vec::new();
        while let Ok(action) = self.action_receiver.try_recv() {
            if let Some(open) = (&*action as &dyn ActionTrait).downcast_ref::<AppOpenPosted>() {
                app_opens.push(open.0.clone());
                continue;
            }
            #[cfg(not(target_arch = "wasm32"))]
            if let Some(completed) = (&*action as &dyn ActionTrait)
                .downcast_ref::<FileDialogLoadAction>()
                .cloned()
            {
                self.new_actions.push(Box::new(completed.0));
                continue;
            }
            #[cfg(not(target_arch = "wasm32"))]
            if self.handle_native_file_dialog_action(&action) {
                continue;
            }
            self.new_actions.push(action);
        }
        for open in app_opens {
            // A relaunch of a single-instance app means "show me the app".
            if open.source == AppOpenSource::SecondInstance {
                self.show_to_person();
            }
            self.call_event_handler(&Event::AppOpen(open));
        }
        self.handle_actions();
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn handle_native_file_dialog_action(&mut self, action: &ActionSend) -> bool {
        let action = match (&**action as &dyn ActionTrait).downcast_ref::<FileDialogAction>() {
            // Already complete. Forward the original selection without cloning every name and handle.
            Some(FileDialogAction::FileOpened { .. }) | None => return false,
            Some(action) => action.clone(),
        };
        match action {
            FileDialogAction::FileSelected { id, paths } => {
                let Some(pending) = self.file_dialogs.finish(id) else {
                    return false;
                };
                if !pending.want_bytes {
                    return false;
                }
                match self.task_pool().submit_internal(crate::thread::Class::Background, move || {
                    Cx::post_action(FileDialogLoadAction(load_virtual_files_action(
                        id,
                        paths,
                        pending.limits,
                    )));
                }) {
                    Ok(task) => task.detach(),
                    Err(error) => crate::error!("file dialog load refused by the task pool: {error}"),
                }
                true
            }
            FileDialogAction::FileCancelled { id } => {
                self.file_dialogs.finish(id);
                false
            }
            _ => false,
        }
    }

    /// Enqueues an action from a background thread context.
    ///
    /// This will produce a bare action, *not* a widget action,
    /// so you cannot use `as_widget_action()` when handling this action.
    ///
    /// Actions reach the app in the order they were posted, and only after
    /// `Event::Startup`: one posted earlier (from `AppMain::init_process`, a
    /// worker started before the `Cx`, during a background launch) is kept
    /// until then, also when no `Cx` exists yet. Once the app's `Cx` was
    /// dropped (it shuts down; on mobile, it is torn down in the background)
    /// the action is discarded: a background thread (a tokio task, a
    /// `robius-*` crate callback, etc.) racing app teardown is normal and
    /// must not panic the whole process.
    pub fn post_action(action: impl ActionTrait + Send) {
        let Ok(mut sink) = ACTION_SINK.lock() else {
            // The mutex is poisoned (a thread panicked while holding it).
            // Nothing useful we can do — drop the action.
            return;
        };
        // Only signal the UI when a live `Cx` actually has the action.
        if sink.post(Box::new(action)) {
            SignalToUI::set_action_signal();
        }
    }

    pub fn action(&mut self, action: impl ActionTrait) {
        self.new_actions.push(Box::new(action));
    }

    /// Adds the given `actions` back into the set of existing queued actions.
    ///
    /// This is useful when you want to allow other widgets elsewhere in the UI tree
    /// to receive the given `actions`, e.g., after you have previously captured them
    /// using `capture_actions()`.
    pub fn extend_actions(&mut self, actions: ActionsBuf) {
        self.new_actions.extend(actions);
    }

    pub fn map_actions<F, G, R>(&mut self, f: F, g: G) -> R
    where
        F: FnOnce(&mut Cx) -> R,
        G: FnOnce(&mut Cx, ActionsBuf) -> ActionsBuf,
    {
        let start = self.new_actions.len();
        let r = f(self);
        let end = self.new_actions.len();
        if start != end {
            let buf = self.new_actions.drain(start..end).collect();
            let buf = g(self, buf);
            self.new_actions.extend(buf);
        }
        r
    }

    pub fn mutate_actions<F, G, R>(&mut self, f: F, g: G) -> R
    where
        F: FnOnce(&mut Cx) -> R,
        G: FnOnce(&mut [Action]),
    {
        let start = self.new_actions.len();
        let r = f(self);
        let end = self.new_actions.len();
        if start != end {
            g(&mut self.new_actions[start..end]);
        }
        r
    }

    /// Captures the actions emitted by the given closure `f` and returns them.
    ///
    /// This allows you to handle the actions directly before they are delivered
    /// to other widgets in the UI tree, enabling you to optionally prevent some or all
    /// of the actions from being delivered to all other widgets.
    ///
    /// If you *do* want some or all of the returned `actions` to be delivered
    /// to other widgets in the UI tree, you can call `extend_actions()` to enqueue them
    /// back into the set of existing actions.
    ///
    /// If `f` panics, the actions queued before the call are kept, ahead of those it emitted.
    pub fn capture_actions<F>(&mut self, f: F) -> ActionsBuf
    where
        F: FnOnce(&mut Cx),
    {
        struct Restore<'a> {
            cx: &'a mut Cx,
            before: ActionsBuf,
        }
        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                self.before.append(&mut self.cx.new_actions);
                std::mem::swap(&mut self.cx.new_actions, &mut self.before);
            }
        }
        let before = std::mem::take(&mut self.new_actions);
        let restore = Restore { cx: self, before };
        f(&mut *restore.cx);
        std::mem::take(&mut restore.cx.new_actions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::makepad_network::mpsc::channel;

    /// Actions posted before the first `Cx` wait, reach its channel first and in order when it
    /// arrives, and once its receiver is gone a post is discarded without a signal.
    #[test]
    fn early_actions_reach_the_first_cx_in_order_and_late_ones_are_discarded() {
        let mut sink = ActionSink::Early(Vec::new());
        for n in 0..3u32 {
            assert!(!sink.post(Box::new(n)), "no Cx to signal yet");
        }
        let (sender, receiver) = channel::<ActionSend>();
        sink.install(sender);
        assert!(sink.post(Box::new(3u32)));
        let received: Vec<u32> = std::iter::from_fn(|| receiver.try_recv().ok())
            .map(|action| *(&*action as &dyn ActionTrait).downcast_ref::<u32>().expect("a u32 action"))
            .collect();
        assert_eq!(received, [0, 1, 2, 3]);
        drop(receiver);
        assert!(!sink.post(Box::new(4u32)), "the Cx is gone");
    }

    /// Direct `handle_action_receiver` drains posted actions even on a bare `Cx` that never ran
    /// `Event::Startup`, while the event-loop pump holds them until `Event::Startup`.
    #[test]
    fn direct_handle_action_receiver_delivers_without_startup_while_event_loop_pump_waits() {
        use std::sync::{Arc, Mutex};
        let seen = Arc::new(Mutex::new(Vec::<u32>::new()));
        let seen_cb = seen.clone();
        let mut cx = Cx::new(Box::new(move |_, event| {
            if let Event::Actions(actions) = event {
                for action in actions {
                    if let Some(&n) = action.downcast_ref::<u32>() {
                        seen_cb.lock().unwrap().push(n);
                    }
                }
            }
        }));
        let (sender, receiver) = channel::<ActionSend>();
        cx.action_receiver = receiver;

        sender.send(Box::new(1u32)).unwrap();
        cx.pump_action_receiver_if_started();
        assert!(seen.lock().unwrap().is_empty(), "event-loop pump waits for Startup");

        cx.handle_action_receiver();
        assert_eq!(*seen.lock().unwrap(), [1], "direct call delivers without Startup");

        sender.send(Box::new(2u32)).unwrap();
        cx.call_event_handler(&Event::Startup);
        cx.pump_action_receiver_if_started();
        assert_eq!(*seen.lock().unwrap(), [1, 2], "event-loop pump delivers once started");
    }
}
