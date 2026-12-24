//! The optional cache (`spec/20-lookup-service.md` §13.6). Off by default, so
//! that a change to a table is seen by the next message.

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// One value, and when it stops being served.
#[derive(Debug)]
struct Entry {
    /// What the service answered.
    value: String,
    /// From when it is asked for again.
    expires: Instant,
    /// When it was last served, to choose which to drop.
    used: Instant,
}

/// Values by request target, at most `max_entries` of them.
#[derive(Debug)]
pub(crate) struct Cache {
    /// How long a value is served; zero is no cache.
    ttl: Duration,
    /// How many are kept.
    max_entries: usize,
    /// The values.
    entries: HashMap<String, Entry>,
}

impl Cache {
    /// An empty cache.
    pub(crate) fn new(ttl: Duration, max_entries: usize) -> Self {
        Self {
            ttl,
            max_entries,
            entries: HashMap::new(),
        }
    }

    /// The value for `target`, unless it has expired by `now`.
    pub(crate) fn get(&mut self, target: &str, now: Instant) -> Option<String> {
        let entry = self.entries.get_mut(target)?;
        if now >= entry.expires {
            self.entries.remove(target);
            return None;
        }
        entry.used = now;
        Some(entry.value.clone())
    }

    /// Keep `value`, dropping whichever was served longest ago when full.
    pub(crate) fn put(&mut self, target: &str, value: &str, now: Instant) {
        // An expiry that cannot be computed is a value that is not kept.
        let Some(expires) = now.checked_add(self.ttl).filter(|expires| *expires > now) else {
            return;
        };
        if !self.entries.contains_key(target) && self.entries.len() >= self.max_entries {
            let oldest = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.used)
                .map(|(target, _)| target.clone());
            if let Some(oldest) = oldest {
                self.entries.remove(&oldest);
            }
        }
        self.entries.insert(
            target.to_owned(),
            Entry {
                value: value.to_owned(),
                expires,
                used: now,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    #[test]
    fn a_value_is_served_until_it_expires() {
        // spec/20-lookup-service.md §13.6.
        let start = Instant::now();
        let mut cache = Cache::new(10 * SECOND, 5);
        cache.put("a", "1", start);
        assert_eq!(cache.get("a", start + 9 * SECOND).as_deref(), Some("1"));
        assert_eq!(cache.get("a", start + 10 * SECOND), None);
        assert_eq!(cache.get("a", start), None, "it was dropped");
    }

    #[test]
    fn a_full_cache_drops_the_one_served_longest_ago() {
        let start = Instant::now();
        let mut cache = Cache::new(100 * SECOND, 2);
        cache.put("a", "1", start);
        cache.put("b", "2", start + SECOND);
        assert!(cache.get("a", start + 2 * SECOND).is_some());
        cache.put("c", "3", start + 3 * SECOND);
        assert_eq!(cache.get("b", start + 4 * SECOND), None);
        assert!(cache.get("a", start + 4 * SECOND).is_some());
        // Replacing one that is there drops nothing.
        cache.put("a", "9", start + 5 * SECOND);
        assert_eq!(cache.get("a", start + 6 * SECOND).as_deref(), Some("9"));
        assert!(cache.get("c", start + 6 * SECOND).is_some());
    }

    #[test]
    fn no_ttl_is_no_cache() {
        let start = Instant::now();
        let mut cache = Cache::new(Duration::ZERO, 5);
        cache.put("a", "1", start);
        assert_eq!(cache.get("a", start), None);
    }
}
