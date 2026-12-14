//! Remembered-set card lists (RSCL). Each region lists the outside cards that refer into it.
//!
//! The GC adds entries while scanning objects. Mutator stores only dirty cards, which the next PGC
//! scans. Stale entries cost only scan time.
//!
//! A list overflows when it or all lists exceed their budget, or when its region is old and full.
//! PGCs skip the region until a global mark or global GC rebuilds the list.

use super::{flags, Region};
use crate::util::linear_scan::Region as RegionTrait;
use crate::util::Address;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

/// Average entry budget. Entries count as four bytes, the total as 4% of the heap.
const AVERAGE_CARDS_PER_REGION: usize = super::REGION_BYTES * 4 / 100 / 4;
/// Per-list limit as a multiple of the average.
const MAX_OVER_AVERAGE: usize = 8;
/// Maximum cards per list.
pub const MAX_CARDS_PER_REGION: usize = AVERAGE_CARDS_PER_REGION * MAX_OVER_AVERAGE;

const SHARDS: usize = 64;

#[derive(Default)]
struct Entry {
    cards: HashSet<Address>,
    overflowed: bool,
}

/// All remembered-set card lists.
pub struct RememberedSets {
    shards: Vec<Mutex<HashMap<Region, Entry>>>,
    /// Total entries.
    entries: AtomicUsize,
    /// Total entry budget.
    budget: AtomicUsize,
    /// Cards claimed by this PGC, to reset at its end.
    claimed: Mutex<Vec<Address>>,
}

impl Default for RememberedSets {
    fn default() -> Self {
        Self {
            shards: (0..SHARDS).map(|_| Mutex::new(HashMap::new())).collect(),
            entries: AtomicUsize::new(0),
            budget: AtomicUsize::new(usize::MAX),
            claimed: Mutex::new(vec![]),
        }
    }
}

impl RememberedSets {
    fn shard(&self, region: Region) -> &Mutex<HashMap<Region, Entry>> {
        &self.shards[(region.start() >> super::LOG_BYTES_IN_REGION) % SHARDS]
    }

    /// Sets the budget for `regions` regions.
    pub fn set_heap_regions(&self, regions: usize) {
        self.budget.store(
            regions.saturating_mul(AVERAGE_CARDS_PER_REGION),
            Ordering::Relaxed,
        );
    }

    fn overflow_entry(&self, region: Region, e: &mut Entry) {
        self.entries.fetch_sub(e.cards.len(), Ordering::Relaxed);
        e.overflowed = true;
        e.cards = HashSet::new();
        region.set_flag(flags::RS_OVERFLOWED);
    }

    /// Overflows the list of `region`.
    pub fn overflow(&self, region: Region) {
        let mut map = self.shard(region).lock().unwrap();
        let e = map.entry(region).or_default();
        if !e.overflowed {
            self.overflow_entry(region, e);
        }
    }

    /// Adds cards to the list of `region`. Sorting lets one lock cover a shard.
    pub fn add_batch(&self, batch: &mut Vec<(Region, Address)>) {
        batch.sort_unstable_by_key(|(r, c)| {
            (
                (r.start() >> super::LOG_BYTES_IN_REGION) % SHARDS,
                r.start(),
                *c,
            )
        });
        batch.dedup();
        let mut i = 0;
        while i < batch.len() {
            let shard = self.shard(batch[i].0);
            let mut map = shard.lock().unwrap();
            let key = (batch[i].0.start() >> super::LOG_BYTES_IN_REGION) % SHARDS;
            while i < batch.len()
                && (batch[i].0.start() >> super::LOG_BYTES_IN_REGION) % SHARDS == key
            {
                let (region, card) = batch[i];
                let e = map.entry(region).or_default();
                if !e.overflowed && e.cards.insert(card) {
                    let total = self.entries.fetch_add(1, Ordering::Relaxed) + 1;
                    // Over budget, overflow lists above average.
                    if e.cards.len() > MAX_CARDS_PER_REGION
                        || (total > self.budget.load(Ordering::Relaxed)
                            && e.cards.len() > AVERAGE_CARDS_PER_REGION)
                    {
                        self.overflow_entry(region, e);
                    }
                }
                i += 1;
            }
        }
        batch.clear();
    }

    /// Union of the lists, or `None` if one overflowed.
    pub fn cards_of(&self, regions: &[Region]) -> Option<Vec<Address>> {
        let mut all = HashSet::new();
        for &r in regions {
            let map = self.shard(r).lock().unwrap();
            if let Some(e) = map.get(&r) {
                if e.overflowed {
                    return None;
                }
                all.extend(e.cards.iter().copied());
            }
        }
        Some(all.into_iter().collect())
    }

    /// Forgets a freed region.
    pub fn drop_region(&self, region: Region) {
        if let Some(e) = self.shard(region).lock().unwrap().remove(&region) {
            self.entries.fetch_sub(e.cards.len(), Ordering::Relaxed);
        }
    }

    /// Clears all lists.
    pub fn clear_all(&self) {
        for s in self.shards.iter() {
            let mut map = s.lock().unwrap();
            for r in map.keys() {
                r.clear_flag(flags::RS_OVERFLOWED | flags::RS_REBUILDING);
            }
            map.clear();
        }
        self.entries.store(0, Ordering::Relaxed);
    }

    /// At GMP start, empties overflowed lists for rebuilding.
    pub fn prepare_rebuild(&self) {
        for s in self.shards.iter() {
            for (r, e) in s.lock().unwrap().iter_mut() {
                if e.overflowed {
                    e.overflowed = false;
                    r.clear_flag(flags::RS_OVERFLOWED);
                    r.set_flag(flags::RS_REBUILDING);
                }
            }
        }
    }

    /// At GMP end, rebuilt lists become usable.
    pub fn complete_rebuild(&self) {
        for s in self.shards.iter() {
            for r in s.lock().unwrap().keys() {
                r.clear_flag(flags::RS_REBUILDING);
            }
        }
    }

    pub fn add_claimed(&self, cards: &mut Vec<Address>) {
        self.claimed.lock().unwrap().append(cards);
    }

    pub fn take_claimed(&self) -> Vec<Address> {
        std::mem::take(&mut *self.claimed.lock().unwrap())
    }

    /// Entry and overflow counts for logging.
    pub fn stats(&self) -> (usize, usize) {
        let (mut n, mut o) = (0, 0);
        for s in self.shards.iter() {
            for e in s.lock().unwrap().values() {
                n += e.cards.len();
                o += e.overflowed as usize;
            }
        }
        (n, o)
    }
}
