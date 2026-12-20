use crate::*;
use makepad_web_runtime::HostEventKind;
use std::sync::{Arc, Mutex, Weak, mpsc::{sync_channel, SyncSender, RecvTimeoutError}};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub enum WaitCondition {
    Page(wt::AiWaitCondition),
    NetworkIdle,
    FrameCommitted { after_rev: u64 },
}

#[derive(Debug)]
pub struct WaitReport {
    pub matched: bool,
    pub status: wt::AiSettleStatus,
    pub elapsed_ms: u64,
    pub wake_count: usize,
    pub poll_cycles: usize,
    pub condition_checks: usize,
}

/// One callback per context, one coalescing token per waiter. A full channel
/// already guarantees another drain. No waiter consumes another waiter's wake.
#[derive(Default)]
pub(crate) struct Subscribers(Mutex<Vec<Weak<SyncSender<()>>>>);

impl Subscribers {
    pub fn notify(&self) {
        self.0.lock().unwrap().retain(|slot| {
            let Some(tx) = slot.upgrade() else { return false };
            let _ = tx.try_send(());
            true
        });
    }

    pub(crate) fn subscribe(&self) -> (Arc<SyncSender<()>>, std::sync::mpsc::Receiver<()>) {
        let (tx, rx) = sync_channel(1);
        let tx = Arc::new(tx);
        let mut slots = self.0.lock().unwrap();
        slots.retain(|slot| slot.strong_count() > 0);
        slots.push(Arc::downgrade(&tx));
        (tx, rx)
    }
}

impl<H: BrowserHost> AgentEngine<H> {
    fn matches(&self, t: &TargetAddress, condition: &WaitCondition, options: wt::AiSettleOptions,
        status: wt::AiSettleStatus) -> Result<bool, Error>
    {
        use wt::AiWaitCondition::*;
        let (ctx, tab, frame) = (t.context_id, t.tab_id, t.frame_id);
        let cond = match condition {
            WaitCondition::NetworkIdle => return Ok(!status.loading && status.inflight_fetches == 0
                && status.inflight_xhrs == 0 && status.inflight_subresources == 0),
            WaitCondition::FrameCommitted { after_rev } =>
                return Ok(self.host.latest_frame(ctx, tab, frame)?.is_some_and(|f| f.frame_rev > *after_rev)),
            WaitCondition::Page(cond) => cond,
        };
        Ok(match cond {
            Settled => status.is_quiet(options.ignore_continuous_anims),
            LoadComplete => !status.loading && status.ready_state_complete,
            UrlContains { substring } => self.host.a11y_page_state(ctx, tab, frame)?.url.contains(substring),
            SelectorVisible { selector } | SelectorHidden { selector } => {
                let filter = wt::WebA11yFilter {
                    root: Some(wt::AiLocator::Css { selector: selector.clone(), nth: 0 }),
                    viewport_only: true, ..Default::default()
                };
                let snap = self.host.a11y_snapshot(ctx, tab, frame, filter)?;
                matches!(cond, SelectorHidden { .. }) == snap.nodes.is_empty()
            }
            RoleName { .. } | TextPresent { .. } => {
                let snap = self.host.a11y_snapshot(ctx, tab, frame, Default::default())?;
                match cond {
                    RoleName { role, name_contains } => {
                        let name = name_contains.to_ascii_lowercase();
                        snap.nodes.iter().any(|n| role.is_none_or(|r| n.role == r) && n.name.to_ascii_lowercase().contains(&name))
                    }
                    TextPresent { text } => {
                        let needle = text.to_ascii_lowercase();
                        snap.nodes.iter().any(|n| [&n.name, &n.description, &n.value].iter()
                            .any(|s| s.to_ascii_lowercase().contains(&needle)))
                    }
                    _ => unreachable!(),
                }
            }
        })
    }

    pub fn wait(&self, t: &TargetAddress, condition: WaitCondition, options: wt::AiSettleOptions)
        -> Result<WaitReport, Error>
    {
        let start = Instant::now();
        let timeout = Duration::from_millis(options.timeout_ms);
        let window = Duration::from_millis(options.quiet_ms);
        let (_subscription, rx) = t.session_id.0.wake.subscribe();
        self.validate(t)?;
        let (ctx, tab, frame) = (t.context_id, t.tab_id, t.frame_id);
        let (mut seq, _) = self.host.poll_events(ctx, 0, 0)?;
        let (mut wake_count, mut poll_cycles, mut condition_checks) = (0, 0, 0);
        let mut quiet = None;
        let mut status = wt::AiSettleStatus::default();
        let mut check = true;
        loop {
            if check {
                condition_checks += 1;
                status = self.host.a11y_settle_status(ctx, tab, frame)?;
                let matched = self.matches(t, &condition, options, status)?;
                self.validate(t)?;
                if !matched || quiet.is_some_and(|(generation, _)| generation != status.dom_generation) {
                    quiet = None;
                }
                if matched { quiet.get_or_insert((status.dom_generation, Instant::now())); }
            }

            // Query replies can themselves wake the site. Re-evaluate only on
            // relevant changes, never on a bare transport notification.
            poll_cycles += 1;
            let (head, events) = self.host.poll_events(ctx, seq, usize::MAX)?;
            seq = head;
            let changed = events.iter().any(|e| match e.kind {
                HostEventKind::FrameCommitted { tab_id, frame_id, .. } |
                HostEventKind::NavigationCommitted { tab_id, frame_id, .. } |
                HostEventKind::DomSettled { tab_id, frame_id, .. } |
                HostEventKind::LoadFinished { tab_id, frame_id, .. } |
                HostEventKind::ProcessCrashed { tab_id, frame_id, .. } => tab == tab_id && frame == frame_id,
                HostEventKind::NetworkActivityChanged { tab_id, .. } => tab == tab_id,
                HostEventKind::ContextDestroyed { .. } => true,
                _ => false,
            });
            let left = timeout.saturating_sub(start.elapsed());
            if changed && !left.is_zero() {
                if events.iter().any(|e| matches!(e.kind, HostEventKind::NetworkActivityChanged { tab_id, .. } if tab == tab_id)) {
                    quiet = None;
                }
                check = true;
                continue;
            }
            let remaining = quiet.map(|(_, at)| window.saturating_sub(at.elapsed()));
            let matched = !changed && remaining == Some(Duration::ZERO);
            if matched || left.is_zero() {
                self.validate(t)?;
                return Ok(WaitReport {
                    matched, status, elapsed_ms: start.elapsed().as_millis() as u64,
                    wake_count, poll_cycles, condition_checks,
                });
            }
            match rx.recv_timeout(remaining.unwrap_or(left).min(left)) {
                Ok(()) => { wake_count += 1; check = false; }
                Err(RecvTimeoutError::Timeout) => check = true,
                Err(RecvTimeoutError::Disconnected) => return Err(Error::Stale),
            }
        }
    }
}
