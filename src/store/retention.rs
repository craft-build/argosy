//! Which superseded local versions stay on disk.
//!
//! With agents editing memory many times an hour, "the last three" can span
//! minutes. So the count rule is joined by an age rule: the last version
//! written on each day survives for a fortnight. A day's last version is the
//! one it ended on, so the day is the one the version was written on, not the
//! one it was replaced on.

use std::collections::BTreeSet;
use std::time::{Duration, SystemTime};

use super::manifest::Version;

/// Superseded versions kept whatever their age.
pub(super) const KEPT_PREVIOUS: usize = 3;
/// How long the last version of each day is kept.
pub(super) const KEPT_DAYS: u32 = 14;

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// The versions to keep, newest first: the newest [`KEPT_PREVIOUS`], plus the
/// newest one written on each of the last [`KEPT_DAYS`] days. A version
/// written after `now`, by a clock that has since moved back, counts as brand
/// new.
pub(super) fn keep(previous: &[Version], now: SystemTime) -> Vec<Version> {
    let mut days: BTreeSet<u64> = BTreeSet::new();
    previous
        .iter()
        .copied()
        .enumerate()
        .filter(|(index, version)| {
            let newest_of_day = days.insert(day(version.since));
            *index < KEPT_PREVIOUS || (newest_of_day && age(version.since, now) < DAY * KEPT_DAYS)
        })
        .map(|(_, version)| version)
        .collect()
}

/// How long ago `version` was written; never negative.
fn age(since: SystemTime, now: SystemTime) -> Duration {
    now.duration_since(since).unwrap_or_default()
}

/// The UTC day `time` falls on, as a count from the epoch.
fn day(time: SystemTime) -> u64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() / DAY.as_secs())
}
