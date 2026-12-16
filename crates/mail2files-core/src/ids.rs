//! Hands out mail ids without any state file.
//!
//! An id is the instant of acceptance in milliseconds. The allocator never
//! hands out two ids whose local date and time are equal to the
//! millisecond (it steps forward by one millisecond instead), so names
//! rendered in local time stay apart also in the hour that repeats at the
//! end of daylight saving time; the local times of the last hours are
//! seeded from the trails at start. Within a run a clock that stands still
//! or steps back by less than a second is stepped over, so ids increase; a
//! larger step back is followed (the names show the clock) with a warning.
//! An id in the trails from the future never drags new ids along. The
//! uniqueness of names does not depend on any of this: every name also
//! carries the content hash of the mail.

use std::collections::BTreeMap;

use jiff::{SignedDuration, Timestamp, civil::DateTime, tz::TimeZone};
use tracing::warn;

use crate::mail::MailId;

/// How long local times are remembered; covers the repeated hour.
const RECENT: SignedDuration = SignedDuration::from_hours(3);

const STEP: SignedDuration = SignedDuration::from_millis(1);

pub(crate) struct IdAllocator {
    tz: TimeZone,
    last: Option<Timestamp>,
    recent: BTreeMap<DateTime, Timestamp>,
    /// Test hook: the next id handed out, whatever the clock says.
    #[cfg(test)]
    pub(crate) forced: Option<MailId>,
}

impl IdAllocator {
    pub(crate) fn new(tz: TimeZone) -> Self {
        IdAllocator {
            tz,
            last: None,
            recent: BTreeMap::new(),
            #[cfg(test)]
            forced: None,
        }
    }

    /// Takes the local times of recent ids found in the trails into account
    /// (relative to `now`).
    pub(crate) fn seed(&mut self, ids: impl IntoIterator<Item = MailId>, now: Timestamp) {
        let from = now - RECENT;
        let until = now + RECENT;
        for id in ids {
            let at = id.timestamp();
            if at >= from && at <= until {
                self.recent.insert(id.local_in(&self.tz), at);
            }
        }
    }

    /// The next id for a mail accepted at `now`.
    pub(crate) fn next(&mut self, now: Timestamp) -> MailId {
        #[cfg(test)]
        if let Some(id) = self.forced.take() {
            return id;
        }
        let mut at = MailId::at(now).timestamp();
        if let Some(last) = self.last
            && at <= last
        {
            if last - at < SignedDuration::from_secs(1) {
                at = last + STEP;
            } else {
                warn!(previous = %last, now = %at, "clock moved backwards; names follow the clock");
            }
        }
        loop {
            let local = MailId::at(at).local_in(&self.tz);
            if let std::collections::btree_map::Entry::Vacant(slot) = self.recent.entry(local) {
                slot.insert(at);
                break;
            }
            at += STEP;
        }
        self.last = Some(at);
        let from = at - RECENT;
        self.recent.retain(|_, t| *t >= from);
        MailId::at(at)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(text: &str) -> Timestamp {
        text.parse().unwrap()
    }

    #[test]
    fn ids_increase_also_when_the_clock_stands_still_or_goes_back() {
        let mut ids = IdAllocator::new(TimeZone::UTC);
        let a = ids.next(ts("2030-01-02T10:20:30.042Z"));
        let b = ids.next(ts("2030-01-02T10:20:30.042Z"));
        let c = ids.next(ts("2030-01-02T10:20:30.000Z"));
        assert_eq!(a.to_string(), "2030-01-02_10-20-30.042Z");
        assert_eq!(b.to_string(), "2030-01-02_10-20-30.043Z");
        assert_eq!(c.to_string(), "2030-01-02_10-20-30.044Z");
        // A large step back is followed.
        let d = ids.next(ts("2030-01-02T10:00:00Z"));
        assert_eq!(d.to_string(), "2030-01-02_10-00-00.000Z");
    }

    #[test]
    fn seeded_local_times_are_not_repeated_and_the_future_is_ignored() {
        let now = ts("2030-01-02T10:20:30.042Z");
        let mut ids = IdAllocator::new(TimeZone::UTC);
        ids.seed(
            [
                "2030-01-02_10-20-30.042Z".parse().unwrap(),
                "2099-01-01_00-00-00.000Z".parse().unwrap(),
            ],
            now,
        );
        assert_eq!(ids.next(now).to_string(), "2030-01-02_10-20-30.043Z");
        assert_eq!(
            ids.next(ts("2030-01-02T10:21:00Z")).to_string(),
            "2030-01-02_10-21-00.000Z",
            "not dragged to 2099"
        );
    }

    #[test]
    fn local_times_never_repeat_in_the_repeated_hour() {
        // 2030-10-27: Berlin goes from 03:00 CEST back to 02:00 CET.
        let berlin = TimeZone::get("Europe/Berlin").unwrap();
        let mut ids = IdAllocator::new(berlin.clone());
        // 02:30:00.123 CEST = 00:30:00.123Z
        let first = ids.next(ts("2030-10-27T00:30:00.123Z"));
        // One hour later the local clock shows 02:30:00.123 again (CET).
        let second = ids.next(ts("2030-10-27T01:30:00.123Z"));
        assert_eq!(
            first.local_in(&berlin).to_string(),
            "2030-10-27T02:30:00.123"
        );
        assert_eq!(
            second.local_in(&berlin).to_string(),
            "2030-10-27T02:30:00.124"
        );
        assert_eq!(second.to_string(), "2030-10-27_01-30-00.124Z");
        // Also after a restart: the trails give the local times back.
        let mut again = IdAllocator::new(berlin.clone());
        again.seed([first], ts("2030-10-27T01:30:00.123Z"));
        let third = again.next(ts("2030-10-27T01:30:00.123Z"));
        assert_eq!(
            third.local_in(&berlin).to_string(),
            "2030-10-27T02:30:00.124"
        );
    }
}
