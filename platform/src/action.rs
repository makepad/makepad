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

use std::sync::{atomic::{AtomicBool, Ordering}, Mutex};

pub(crate) static ACTION_SENDER_GLOBAL: Mutex<Option<Sender<ActionSend>>> = Mutex::new(None);
/// Whether the live `Cx` sent `Event::Startup`, since `Cx::post_action` drops actions posted before it.
pub(crate) static IS_STARTED: AtomicBool = AtomicBool::new(false);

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
    /// If there is no live `Cx` to receive the action — because one has not
    /// been created yet, or (commonly on mobile) because the app is shutting
    /// down or being backgrounded and the `Cx` was already dropped — the
    /// action is silently discarded. A background thread (a tokio task, a
    /// `robius-*` crate callback, etc.) racing app teardown is normal and
    /// must not panic the whole process.
    ///
    /// Actions posted before `Event::Startup` are dropped too, on every platform,
    /// so the app never gets one from before its UI existed.
    pub fn post_action(action: impl ActionTrait + Send) {
        if IS_STARTED.load(Ordering::Acquire) {
            Self::send_action(Box::new(action));
        }
    }

    /// Enqueues one of makepad's own actions, which waits for `Event::Startup` (`Event::AppOpen`).
    pub(crate) fn send_action(action: ActionSend) {
        let Ok(mut sender_guard) = ACTION_SENDER_GLOBAL.lock() else {
            // The mutex is poisoned (a thread panicked while holding it).
            // Nothing useful we can do — drop the action.
            return;
        };
        let Some(sender) = sender_guard.as_mut() else {
            // No `Cx` has installed an action sender (yet / anymore).
            return;
        };
        // `send` fails once the `Cx`'s receiver has been dropped at shutdown.
        // Only signal the UI when the action was actually enqueued.
        if sender.send(action).is_ok() {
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
    pub fn capture_actions<F>(&mut self, f: F) -> ActionsBuf
    where
        F: FnOnce(&mut Cx),
    {
        let mut actions = Vec::new();
        std::mem::swap(&mut self.new_actions, &mut actions);
        f(self);
        std::mem::swap(&mut self.new_actions, &mut actions);
        actions
    }
}
