//! Copy destinations.
//!
//! Each age has a current range that workers take buffers from. When it runs out, a hole in an old
//! region of that age is used, then a new region.

use super::{cards, flags, Region, RegionState};
use crate::util::linear_scan::Region as RegionTrait;
use crate::util::Address;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

/// Smallest hole worth keeping.
pub const MIN_HOLE_BYTES: usize = cards::BYTES_IN_CARD;

/// A free range of an old region.
pub type Hole = (Address, Address);

struct Destination {
    cursor: Address,
    limit: Address,
    /// Unused end of a copy region, which may carry over to the next GC. Otherwise a hole.
    tail: bool,
    /// Holes of this age usable in this GC.
    holes: Vec<Hole>,
}

impl Default for Destination {
    fn default() -> Self {
        Self {
            cursor: Address::ZERO,
            limit: Address::ZERO,
            tail: false,
            holes: vec![],
        }
    }
}

impl Destination {
    fn remaining(&self) -> usize {
        self.limit - self.cursor
    }

    fn clear(&mut self) {
        self.cursor = Address::ZERO;
        self.limit = Address::ZERO;
        self.tail = false;
    }

    fn region(&self) -> Option<Region> {
        (self.remaining() > 0).then(|| Region::from_unaligned_address(self.cursor))
    }
}

/// Copy destinations of a region space.
pub struct Destinations {
    ages: Vec<Mutex<Destination>>,
    /// Holes per region, between GCs.
    holes: Mutex<HashMap<Region, Vec<Hole>>>,
    /// Bytes of holes used.
    pub hole_bytes_taken: AtomicUsize,
}

/// A range handed out for copies.
pub struct Carved {
    pub start: Address,
    pub end: Address,
    /// Wasted bytes of the previous destination.
    pub discarded: usize,
}

impl Destinations {
    pub fn new(max_age: u8) -> Self {
        Self {
            ages: (0..=max_age).map(|_| Default::default()).collect(),
            holes: Default::default(),
            hole_bytes_taken: AtomicUsize::new(0),
        }
    }

    /// Takes `min` to `preferred` bytes for age `age`, calling `new_region` if needed. `None` if
    /// that fails.
    pub fn carve(
        &self,
        age: u8,
        min: usize,
        preferred: usize,
        new_region: impl FnOnce() -> Option<Region>,
    ) -> Option<Carved> {
        let mut d = self.ages[age as usize].lock().unwrap();
        let mut discarded = 0;
        if d.remaining() < min {
            let (cursor, limit, tail) = match d.holes.iter().position(|(s, e)| *e - *s >= min) {
                Some(i) => {
                    let (s, e) = d.holes.swap_remove(i);
                    (s, e, false)
                }
                None => {
                    let r = new_region()?;
                    (r.start(), r.end(), true)
                }
            };
            discarded = d.remaining();
            d.cursor = cursor;
            d.limit = limit;
            d.tail = tail;
        }
        let start = d.cursor;
        let end = start + d.remaining().min(usize::max(min, preferred));
        d.cursor = end;
        if !d.tail {
            self.hole_bytes_taken
                .fetch_add(end - start, Ordering::Relaxed);
        }
        Some(Carved {
            start,
            end,
            discarded,
        })
    }

    /// Returns `[cursor, limit)` if it was the last range taken for `age`.
    pub fn give_back(&self, age: u8, cursor: Address, limit: Address) -> bool {
        let mut d = self.ages[age as usize].lock().unwrap();
        if d.cursor != limit || cursor >= limit {
            return false;
        }
        d.cursor = cursor;
        true
    }

    /// Replaces the holes of `region`.
    pub fn set_holes(&self, region: Region, holes: Vec<Hole>) {
        self.drop_tails_if(|r| r == region);
        let mut map = self.holes.lock().unwrap();
        if holes.is_empty() {
            map.remove(&region);
        } else {
            map.insert(region, holes);
        }
    }

    /// Bytes in the holes of `region`.
    pub fn hole_bytes(&self, region: Region) -> usize {
        self.holes
            .lock()
            .unwrap()
            .get(&region)
            .map_or(0, |h| h.iter().map(|(s, e)| *e - *s).sum())
    }

    /// Forgets a freed region.
    pub fn drop_region(&self, region: Region) {
        self.drop_tails_if(|r| r == region);
        self.holes.lock().unwrap().remove(&region);
    }

    fn drop_tails_if(&self, f: impl Fn(Region) -> bool) {
        for d in self.ages.iter() {
            let mut d = d.lock().unwrap();
            if d.region().is_some_and(&f) {
                d.clear();
            }
        }
    }

    /// Forgets all destinations after a global GC.
    pub fn clear(&self) {
        for d in self.ages.iter() {
            let mut d = d.lock().unwrap();
            d.clear();
            d.holes.clear();
        }
        self.holes.lock().unwrap().clear();
    }

    /// Prepares destinations for a GC. Skips evacuated regions and claims the cards of every range
    /// that may receive copies. Returns the claimed cards.
    pub fn prepare_collection(&self) -> Vec<Address> {
        self.drop_tails_if(|r| r.has_flag(flags::IN_CS));
        let mut claimed = vec![];
        let mut claim = |start: Address, end: Address| {
            let mut c = start;
            while c < end {
                if cards::claim_and_clear(c, 0) {
                    claimed.push(c);
                }
                c += cards::BYTES_IN_CARD;
            }
        };
        for d in self.ages.iter() {
            let mut d = d.lock().unwrap();
            if d.remaining() > 0 {
                // Skip the card that holds objects.
                d.cursor = d.cursor.align_up(cards::BYTES_IN_CARD).min(d.limit);
                claim(d.cursor, d.limit);
            }
        }
        self.holes.lock().unwrap().retain(|r, holes| {
            if r.has_flag(flags::IN_CS) {
                return false;
            }
            if r.state() != RegionState::Old {
                return true;
            }
            let mut d = self.ages[r.age() as usize].lock().unwrap();
            for &(start, end) in holes.iter() {
                claim(start, end);
                d.holes.push((start, end));
            }
            false
        });
        claimed
    }

    /// Ends a GC. Returns unused holes to their regions and carries over unused region ends unless
    /// `drop_tail` rejects them.
    pub fn finish_collection(&self, drop_tail: impl Fn(Region) -> bool) {
        let mut map = self.holes.lock().unwrap();
        for d in self.ages.iter() {
            let mut d = d.lock().unwrap();
            let mut unused = std::mem::take(&mut d.holes);
            if !d.tail {
                let start = d.cursor.align_up(cards::BYTES_IN_CARD);
                if d.remaining() > 0 && d.limit >= start + MIN_HOLE_BYTES {
                    unused.push((start, d.limit));
                }
                d.clear();
            } else if d.region().is_none_or(&drop_tail) {
                d.clear();
            }
            for (start, end) in unused {
                map.entry(Region::from_unaligned_address(start))
                    .or_default()
                    .push((start, end));
            }
        }
    }
}

/// Finds the holes between live objects, given in address order.
pub struct HoleFinder {
    free_from: Address,
    end: Address,
    holes: Vec<Hole>,
}

impl HoleFinder {
    /// For the range `[start, end)`.
    pub fn new(start: Address, end: Address) -> Self {
        Self {
            free_from: start,
            end,
            holes: vec![],
        }
    }

    fn free_until(&mut self, until: Address) {
        let start = self.free_from.align_up(cards::BYTES_IN_CARD);
        let end = until.align_down(cards::BYTES_IN_CARD);
        if end >= start + MIN_HOLE_BYTES {
            self.holes.push((start, end));
        }
    }

    /// Records a live object.
    pub fn live(&mut self, start: Address, bytes: usize) {
        self.free_until(start);
        self.free_from = self.free_from.max(start + bytes);
    }

    pub fn finish(mut self) -> Vec<Hole> {
        self.free_until(self.end);
        self.holes
    }
}
