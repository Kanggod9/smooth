//! A banner of Windows that was put away because we say the same. If there is nothing to say, it has to come back.
use std::collections::HashSet;
use std::time::{Duration, Instant};

/// The notification may be read a moment before its banner shows.
const BEFORE: Duration = Duration::from_secs(2);

/// Keep just the ids that arrived behind the lock screen. A fresh read after unlock
/// must confirm them before their time in the pill starts. Reads already in flight
/// (even one from a previous unlock) cannot do that.
#[derive(Debug, Default)]
pub struct Pending {
    locked: bool,
    round: u64,
    checking: bool,
    ids: HashSet<u32>,
}
impl Pending {
    pub fn locked(&self) -> bool {
        self.locked
    }
    pub fn lock(&mut self) {
        self.locked = true;
        self.checking = false;
    }
    /// The number to send with the request for a current list, once per unlock.
    pub fn unlock(&mut self) -> Option<u64> {
        if !std::mem::take(&mut self.locked) {
            return None;
        }
        self.round = self.round.wrapping_add(1);
        self.checking = true;
        Some(self.round)
    }
    /// Reading stopped or permission was withdrawn. The session may still be locked.
    pub fn clear(&mut self) {
        self.ids.clear();
        self.checking = false;
    }
    /// Which notifications can be announced now, and whether this is the first list after unlock.
    pub fn receive(&mut self, present: impl Iterator<Item = u32>, new: Vec<u32>, checked: Option<u64>) -> (Vec<u32>, bool) {
        if !self.locked && !self.checking {
            return (new, false);
        }
        self.ids.extend(new);
        let present: HashSet<_> = present.collect();
        self.ids.retain(|id| present.contains(id));
        if self.checking && checked == Some(self.round) {
            self.checking = false;
            return (self.ids.drain().collect(), true);
        }
        (vec![], false)
    }
}

#[derive(Debug, Default)]
pub struct Banner {
    shown: Option<Instant>,
    told: Option<Instant>,
    asked: Option<Instant>,
    /// A confirmed backlog can appear in several groups as the desktop returns.
    /// Keep the original time and at most one match per remaining notification.
    unlocked: Option<(Instant, usize)>,
}
impl Banner {
    /// Windows has shown a banner, and it was put away. Is it one that is needed?
    pub fn shown(&mut self, now: Instant) -> bool {
        if self.asked.take().is_some_and(|a| now.saturating_duration_since(a) <= BEFORE) {
            self.shown = None;
            return true;
        }
        if let Some((at, left)) = self.unlocked.take() {
            if now.saturating_duration_since(at) <= Duration::from_secs(5) {
                self.unlocked = (left > 1).then(|| (at, left - 1));
                self.shown = None;
                return false;
            }
        }
        self.shown = Some(now);
        false
    }
    /// There is a new notification, and we know what to do with it.
    pub fn told(&mut self, now: Instant) {
        self.told = Some(now);
    }
    /// The banner that arrived before the fresh list consumes one match too.
    pub fn replayed(&mut self, now: Instant, count: usize) {
        let mut left = count;
        if left > 0 && self.shown.take().is_some() {
            left -= 1;
        }
        self.unlocked = (left > 0).then_some((now, left));
    }
    pub fn cancel_replay(&mut self) {
        self.unlocked = None;
    }
    /// There is one that needs its banner, but the banner is not there yet.
    pub fn asked(&mut self, now: Instant) {
        self.asked = Some(now);
    }
    /// Asked some time after the banner: is it still not known what it was about?
    pub fn missed(&mut self) -> bool {
        self.shown.take().is_some_and(|s| self.told.is_none_or(|t| t + BEFORE < s))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_still_present_arrivals_are_announced_once_after_unlock() {
        let mut p = Pending::default();
        let all = || [1, 2, 3].into_iter();
        assert_eq!(p.receive(all(), vec![], None), (vec![], false), "startup history");
        p.lock();
        assert_eq!(p.receive(all(), vec![2, 3], None), (vec![], false));
        p.lock();
        let check = p.unlock().unwrap();
        assert!(p.unlock().is_none(), "duplicate unlock");
        assert_eq!(p.receive([1, 3, 4].into_iter(), vec![4], None), (vec![], false), "read started before unlock");
        let (mut ids, replay) = p.receive([1, 2, 3, 5].into_iter(), vec![5], Some(check));
        ids.sort();
        assert!(replay);
        assert_eq!(ids, [3, 5], "2 disappeared earlier, 4 expired before the confirmed read");
        assert_eq!(p.receive(all(), vec![], Some(check)), (vec![], false));
        assert_eq!(p.receive(all(), vec![2], None), (vec![2], false), "normal delivery resumes");
    }
    #[test]
    fn a_second_lock_invalidates_an_in_flight_check() {
        let mut p = Pending::default();
        p.lock();
        p.receive([1].into_iter(), vec![1], None);
        let first = p.unlock();
        p.lock();
        assert_eq!(p.receive([1].into_iter(), vec![], first), (vec![], false));
        let second = p.unlock();
        assert_ne!(first, second);
        assert_eq!(p.receive([1].into_iter(), vec![], first), (vec![], false));
        assert_eq!(p.receive([1].into_iter(), vec![], second), (vec![1], true));
        p.lock();
        p.receive([2].into_iter(), vec![2], None);
        p.clear();
        assert!(p.locked());
        let check = p.unlock();
        assert_eq!(p.receive([2].into_iter(), vec![], check), (vec![], true), "permission was withdrawn");
    }
    #[test]
    fn a_banner_delayed_by_the_lock_screen_matches_the_confirmed_read_once() {
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        let mut b = Banner::default();
        b.told(start);
        b.shown(at(120));
        b.replayed(at(121), 1);
        assert!(!b.missed(), "banner first");
        b.shown(at(125));
        assert!(b.missed(), "that notification was already matched");
        b.replayed(at(300), 1);
        assert!(!b.shown(at(304)));
        assert!(!b.missed(), "read first");
        b.shown(at(305));
        assert!(b.missed(), "other banners still have a fallback");
        b.replayed(at(400), 1);
        b.shown(at(406));
        assert!(b.missed(), "unmatched unlock did not turn off the fallback");
    }
    #[test]
    fn an_unlock_can_announce_several_groups_without_extending_the_deadline() {
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        let mut b = Banner::default();
        b.replayed(start, 3);
        for second in [1, 4, 5] {
            assert!(!b.shown(at(second)));
            assert!(!b.missed(), "confirmed group at {second}s");
        }
        b.shown(at(5));
        assert!(b.missed(), "no more confirmed messages");

        b.shown(at(19));
        b.replayed(at(20), 2);
        assert!(!b.missed());
        b.shown(at(24));
        assert!(!b.missed());
        b.shown(at(25));
        assert!(b.missed(), "the early group counted");

        b.replayed(at(30), 5);
        b.told(at(31));
        b.shown(at(34));
        assert!(!b.missed(), "a live message did not cancel the backlog");
        b.shown(at(36));
        assert!(b.missed(), "the last match did not extend the deadline");
    }
    #[test]
    fn replay_never_overrides_an_action_or_survives_another_lock() {
        let start = Instant::now();
        let mut b = Banner::default();
        b.replayed(start, 3);
        b.asked(start);
        assert!(b.shown(start));
        assert!(!b.missed());
        b.cancel_replay();
        b.shown(start);
        assert!(b.missed());
        b.shown(start);
        b.replayed(start, 0);
        assert!(b.missed(), "empty read cannot explain a banner");
    }
    #[test]
    fn a_banner_nobody_can_explain_comes_back() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut b = Banner::default();
        assert!(!b.missed(), "there was none");
        b.shown(at(0));
        assert!(b.missed());
        assert!(!b.missed(), "once is enough");
        // Whichever of the two comes first.
        for (shown, told) in [(10_000, 10_800), (20_000, 19_500)] {
            b.shown(at(shown));
            b.told(at(told));
            assert!(!b.missed());
        }
        // That was about the one before.
        b.shown(at(30_000));
        assert!(b.missed());
    }
    #[test]
    fn a_banner_that_is_needed_may_come_later() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut b = Banner::default();
        assert!(!b.shown(at(0)));
        b.asked(at(100));
        assert!(b.shown(at(300)));
        assert!(!b.shown(at(400)), "only that one");
        b.asked(at(1000));
        assert!(!b.shown(at(9000)), "there was none for it");
    }
}
