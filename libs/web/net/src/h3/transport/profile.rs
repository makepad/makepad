//! Every live `h3` route outlasts a restart until its `ma` runs out, so the
//! first visit after one already starts on QUIC. The browser's existing HTTP
//! cache writer owns the disk work. A profile or wire profile never borrows
//! another's routes; every initiator's dial still passes its own address policy.
use super::{lock, mpsc, now_secs, H2Profile, NetworkContext, Origin, Sessions};
use crate::storage::{self, paged::{self, Direction, Durability, PagedDb}};
use crate::Url;
use std::ops::Bound::{Excluded, Included};

fn https(value: &[u8]) -> Option<Origin> {
    let name = std::str::from_utf8(value).ok()?;
    let origin = Url::parse(name).ok()?.origin();
    (name.starts_with("https://") && origin.to_string() == name).then_some(origin)
}

impl NetworkContext {
    fn services(&self) -> impl Iterator<Item = ([u8; 2], &Sessions)> {
        [(b's', H2Profile::Safari), (b'c', H2Profile::Chromium)].into_iter()
            .map(move |(wire, profile)| ([b'a', wire], self.stack(profile).service.sessions.as_ref()))
    }

    pub(crate) fn restore_alternatives(&self, db: &PagedDb) -> paged::Result<()> {
        let view = db.snapshot()?;
        let mut rows = view.scan(Included(b"a"), Excluded(b"b"), Direction::Next)?;
        let now = now_secs();
        let mut unknown = Vec::new();
        while let Some((key, value)) = rows.next_row(&view)? {
            let route = self.services().find(|(prefix, _)| key.starts_with(prefix)).zip(https(&key[2.min(key.len())..]));
            let Some(((_, sessions), origin)) = route else {
                unknown.push(key);
                continue;
            };
            let mut state = lock(&sessions.state);
            if let Some((expires, authority)) = value.split_at_checked(8) {
                let expires = u64::from_be_bytes(expires.try_into().unwrap());
                if let Some(Origin::Tuple { host, port, .. }) = https(authority).filter(|_| expires > now) {
                    let age = expires - now;
                    state.offered.update(&origin, &format!("h3=\"{host}:{port}\"; ma={age}"), now);
                    continue;
                }
            }
            // Reclaim expired rows with the next background flush.
            state.dirty.insert(origin);
        }
        drop(rows);
        drop(view);
        // A row this build cannot read is no route: it goes, as a damaged cache entry does.
        if !unknown.is_empty() {
            let mut tx = db.write()?;
            for key in &unknown { tx.delete(key)?; }
            tx.commit(Durability::Relaxed)?;
        }
        Ok(())
    }

    pub(crate) fn watch_alternatives(&self, wake: &mpsc::SyncSender<()>) {
        for (_, sessions) in self.services() {
            let mut state = lock(&sessions.state);
            state.wake = Some(wake.clone());
            if !state.dirty.is_empty() { let _ = wake.try_send(()); }
        }
    }

    pub(crate) fn flush_alternatives(&self, db: &PagedDb) -> paged::Result<()> {
        if self.services().all(|(_, sessions)| lock(&sessions.state).dirty.is_empty()) { return Ok(()); }
        // Serialize flushes before taking changes. Newer observations of an
        // origin schedule another flush, including when a write fails.
        let mut tx = db.write()?;
        let changes: Vec<_> = self.services().filter_map(|(prefix, sessions)| {
            let mut state = lock(&sessions.state);
            (!state.dirty.is_empty()).then(|| (prefix, sessions, std::mem::take(&mut state.dirty)))
        }).collect();
        let now = now_secs();
        let result = (|| {
            for (prefix, sessions, origins) in &changes {
                for origin in origins {
                    let mut key = prefix.to_vec();
                    key.extend_from_slice(origin.to_string().as_bytes());
                    let alt = lock(&sessions.state).offered.stored(origin).cloned();
                    if let Some(endpoint) = alt.filter(|a| a.expires > now) {
                        let mut value = endpoint.expires.to_be_bytes().to_vec();
                        let authority = Origin::Tuple { scheme: "https".into(), host: endpoint.host, port: endpoint.port };
                        value.extend_from_slice(authority.to_string().as_bytes());
                        tx.put(&key, &value)?;
                    } else {
                        tx.delete(&key)?;
                    }
                }
            }
            tx.commit(Durability::Relaxed)
        })();
        if result.is_err() {
            for (_, sessions, origins) in changes { lock(&sessions.state).dirty.extend(origins); }
        } else {
            storage::maintain(db);
        }
        result.map(|_| ())
    }

    pub(crate) fn clear_alternatives(&self, only: Option<&Origin>) {
        for (_, sessions) in self.services() {
            let mut state = lock(&sessions.state);
            if let Some(origin) = only {
                state.update(origin, "clear");
            } else {
                let origins: Vec<_> = state.offered.origins().cloned().collect();
                for origin in origins { state.update(&origin, "clear"); }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn live_routes_survive_a_profile_restart_in_their_wire_profile_only() -> paged::Result<()> {
        let owner = paged::Profile::open(Arc::new(paged::FaultInjectingFs::new()))?;
        let db = storage::database(&owner, b"http-cache", b"responses-v1")?;
        let context = NetworkContext::default();
        let (wake, ready) = mpsc::sync_channel(1);
        context.watch_alternatives(&wake);
        let origin = https(b"https://example.test").unwrap();
        let other = https(b"https://example.test:8443").unwrap();
        let stack = context.stack(H2Profile::Safari);
        let write = db.write()?;
        stack.service.record(&other, &vec![("alt-svc".into(), "h3=\":123\"; ma=300".into())]);
        assert!(ready.try_recv().is_ok(), "an observation only wakes the profile writer");
        let adv = "h3=\"cdn.test:443\"; persist=1; ma=300";
        stack.service.record(&origin, &vec![("Alt-Svc".into(), adv.into())]);
        assert!(ready.try_recv().is_ok());
        let expected = stack.alternative(&origin).unwrap();
        drop(write);
        context.flush_alternatives(&db)?;
        drop(context);
        // A row of an older layout is reclaimed, never read as a route.
        let mut tx = db.write()?;
        tx.put(b"asphttps://stale.test", b"")?;
        tx.commit(Durability::Relaxed)?;
        let fresh = NetworkContext::default();
        fresh.restore_alternatives(&db)?;
        fresh.watch_alternatives(&wake);
        assert!(db.snapshot()?.get(b"asphttps://stale.test")?.is_none());
        let safari = fresh.stack(H2Profile::Safari);
        assert_eq!(safari.alternative(&origin), Some(expected));
        assert_eq!(safari.alternative(&other).map(|a| a.port), Some(123));
        assert!(fresh.stack(H2Profile::Chromium).alternative(&origin).is_none());
        fresh.clear_alternatives(Some(&origin));
        assert!(safari.alternative(&origin).is_none());
        fresh.flush_alternatives(&db)?;
        let reopened = NetworkContext::default();
        reopened.restore_alternatives(&db)?;
        assert!(reopened.stack(H2Profile::Safari).alternative(&origin).is_none());
        assert!(reopened.stack(H2Profile::Safari).alternative(&other).is_some());
        Ok(())
    }
}
