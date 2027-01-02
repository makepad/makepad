//! How a backend's threads tell the sessions that there is something for them. A doorbell holds
//! no code of the app's or the host's: whoever rings one, on whatever thread, under whatever lock
//! of its own, runs only the HAL's signal, a leaf lock.
#![forbid(unsafe_code)]

use crate::{lock, FastMap, Sig};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};

/// Makes pumps look: one session's or every session's.
#[derive(Clone)]
pub struct Doorbell {
    sig: Arc<Sig>,
    rings: Rings,
}

#[derive(Clone, Copy)]
enum Rings {
    /// one session's, with a `Wake` event
    Session(u32),
    /// every session's, each with a `Wake` event when `wake`
    All { wake: bool },
}

impl Doorbell {
    /// Its rings make `session`'s pump return with a `Wake` event.
    pub(crate) fn session(sig: &Arc<Sig>, session: u32) -> Doorbell {
        Doorbell { sig: sig.clone(), rings: Rings::Session(session) }
    }

    /// Its rings make every session's pump look, and return with a `Wake` event when `wake`.
    pub(crate) fn all(sig: &Arc<Sig>, wake: bool) -> Doorbell {
        Doorbell { sig: sig.clone(), rings: Rings::All { wake } }
    }

    pub fn ring(&self) {
        match self.rings {
            Rings::Session(session) => self.sig.wake_session(session),
            Rings::All { wake } => self.sig.notify_all(wake),
        }
    }
}

/// Who hears of a session's window frames besides itself (`World::listeners`).
pub type Listeners = Arc<Mutex<FastMap<u32, Vec<u32>>>>;

/// Makes one session's pump look: what a GPU completion rings for the session that owns it (the
/// pump that steps drains every completion; others' pumps sleep on).
#[derive(Clone)]
pub struct SessionBells(Bells);

#[derive(Clone)]
enum Bells {
    Hal { sig: Arc<Sig>, listeners: Listeners },
    Heard(Sender<(u32, bool)>),
}

impl SessionBells {
    pub(crate) fn new(sig: &Arc<Sig>, listeners: &Listeners) -> SessionBells {
        SessionBells(Bells::Hal { sig: sig.clone(), listeners: listeners.clone() })
    }

    /// Bells of no Hal, for a backend driven by itself: each ring as it was made.
    pub fn heard() -> (SessionBells, Receiver<(u32, bool)>) {
        let (tx, rx) = channel();
        (SessionBells(Bells::Heard(tx)), rx)
    }

    /// `window`: a window frame or presentation, news also for the sessions that hear of the
    /// owner's window frames (its parent, the host).
    pub fn ring(&self, session: u32, window: bool) {
        match &self.0 {
            Bells::Hal { sig, .. } if !window => sig.notify(&[session]),
            Bells::Hal { sig, listeners } => {
                let mut ids = [session; 3];
                let mut n = 1;
                for id in lock(listeners).get(&session).into_iter().flatten().take(2) {
                    ids[n] = *id;
                    n += 1;
                }
                sig.notify(&ids[..n]);
            }
            // (nobody listens any more: nothing to tell)
            Bells::Heard(heard) => drop(heard.send((session, window))),
        }
    }
}
