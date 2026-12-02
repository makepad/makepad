//! The paths an ICE-lite peer may hear and the path it sends to.

use std::collections::VecDeque;
use std::net::SocketAddr;

pub const MAX_CHECKED: usize = 4;
pub const CONSENT_MS: u64 = 30_000;
pub const CONNECT_MS: u64 = 20_000;
const RECENT_CHECKS: usize = 256;

#[derive(Default)]
pub struct CheckedPaths {
    checked: Vec<SocketAddr>,
    remote: Option<SocketAddr>,
    nominated: bool,
    recent: VecDeque<([u8; 12], SocketAddr, u64)>,
}

impl CheckedPaths {
    pub fn new() -> Self {
        Self::default()
    }

    /// Accept an authenticated check unless its transaction was seen from another address.
    pub fn accept(&mut self, check: &[u8], from: SocketAddr, nominated: bool, now_ms: u64) -> bool {
        let Some(id) = check.get(8..20).and_then(|bytes| <[u8; 12]>::try_from(bytes).ok()) else {
            return false;
        };
        while self.recent.front().is_some_and(|&(_, _, at)| now_ms.saturating_sub(at) > CONSENT_MS) {
            self.recent.pop_front();
        }
        if let Some(&(_, first, _)) = self.recent.iter().find(|(seen, _, _)| *seen == id) {
            if first != from {
                return false;
            }
        } else {
            if self.recent.len() == RECENT_CHECKS {
                self.recent.pop_front();
            }
            self.recent.push_back((id, from, now_ms));
        }

        if nominated || !self.nominated {
            self.nominated |= nominated;
            self.remote = Some(from);
        }
        self.checked.retain(|&address| address != from);
        self.checked.push(from);
        if self.checked.len() > MAX_CHECKED {
            let oldest = self.checked.iter().position(|&address| Some(address) != self.remote).unwrap();
            self.checked.remove(oldest);
        }
        true
    }

    pub fn knows(&self, from: SocketAddr) -> bool {
        self.checked.contains(&from)
    }

    pub fn remote(&self) -> Option<SocketAddr> {
        self.remote
    }

    pub fn addresses(&self) -> &[SocketAddr] {
        &self.checked
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checked_paths_follow_nomination_and_reject_replays() {
        let mut paths = CheckedPaths::new();
        let address = |n| SocketAddr::from(([192, 0, 2, n], 5000));
        assert!(paths.accept(&[1; 20], address(1), true, 0));
        assert!(!paths.accept(&[1; 20], address(2), true, 1), "replay from another path");
        assert!(paths.accept(&[1; 20], address(1), true, 1), "STUN retransmission");
        for n in 2..=5 {
            assert!(paths.accept(&[n; 20], address(n), false, 2));
        }
        assert_eq!(paths.addresses(), &[address(1), address(3), address(4), address(5)]);
        assert!(paths.accept(&[6; 20], address(6), true, 3));
        assert!(paths.accept(&[7; 20], address(7), false, 4));
        assert!(paths.knows(address(6)));
        assert_eq!(paths.remote(), Some(address(6)), "plain check preserves nomination");
        assert!(!paths.accept(&[1; 20], address(2), true, CONSENT_MS));
        assert!(paths.accept(&[1; 20], address(2), true, CONSENT_MS + 1), "old transaction expired");

        let mut paths = CheckedPaths::new();
        for id in 0..RECENT_CHECKS as u32 {
            let mut check = [0; 20];
            check[16..20].copy_from_slice(&id.to_be_bytes());
            assert!(paths.accept(&check, address(1), false, 0));
        }
        assert!(!paths.accept(&[0; 20], address(2), true, 1), "the oldest remembered check still rejects a replay");
    }
}
