//! Per-worker copy allocation, one buffer per source age.

use super::{cards, Region, RegionSpace};
use crate::policy::copy_context::PolicyCopyContext;
use crate::util::alloc::allocator::AllocatorContext;
use crate::util::alloc::allocator::{align_allocation_no_fill, fill_alignment_gap};
use crate::util::linear_scan::Region as RegionTrait;
use crate::util::{Address, ObjectReference, VMWorkerThread};
use crate::vm::VMBinding;
use std::sync::Arc;

/// Maximum copy buffer size.
const MAX_TLAB_BYTES: usize = 32 * 1024;
/// A new buffer is this fraction of the bytes this worker copied for the age, between the object
/// size and [`MAX_TLAB_BYTES`].
const TLAB_FRACTION: usize = 4;

#[derive(Clone, Copy)]
struct Tlab {
    cursor: Address,
    limit: Address,
}

impl Default for Tlab {
    fn default() -> Self {
        Self {
            cursor: Address::ZERO,
            limit: Address::ZERO,
        }
    }
}

pub struct RegionCopyContext<VM: VMBinding> {
    tls: VMWorkerThread,
    space: &'static RegionSpace<VM>,
    tlabs: Vec<Tlab>,
    /// Bytes this worker copied, by age.
    copied_by_age: Vec<usize>,
    /// TLAB bytes this worker wasted.
    discarded: usize,
    _context: Arc<AllocatorContext<VM>>,
}

impl<VM: VMBinding> RegionCopyContext<VM> {
    pub(crate) fn new(
        tls: VMWorkerThread,
        context: Arc<AllocatorContext<VM>>,
        space: &'static RegionSpace<VM>,
    ) -> Self {
        Self {
            tls,
            space,
            tlabs: vec![Tlab::default(); space.max_age as usize + 1],
            copied_by_age: vec![0; space.max_age as usize + 1],
            discarded: 0,
            _context: context,
        }
    }

    /// Refills the TLAB of `age` to fit `bytes`. Returns `false` if there is no survivor region,
    /// which aborts the copy.
    ///
    /// Workers share one destination per age.
    pub fn reserve(&mut self, age: u8, bytes: usize) -> bool {
        let need = bytes + VM::MAX_ALIGNMENT;
        let t = &mut self.tlabs[age as usize];
        if !t.cursor.is_zero() && t.cursor + need <= t.limit {
            return true;
        }
        let share = self.copied_by_age[age as usize] / TLAB_FRACTION;
        // Whole cards keep the next buffer aligned.
        let chunk = usize::max(usize::min(share, MAX_TLAB_BYTES), need)
            .next_multiple_of(cards::BYTES_IN_CARD);
        if chunk > Region::BYTES {
            return false; // cannot happen below MAX_REGION_OBJECT_SIZE
        }
        if !t.cursor.is_zero() && !self.space.return_survivor_tail(age, t.cursor, t.limit) {
            self.discarded += t.limit - t.cursor;
        }
        *t = Tlab::default();
        let Some((start, end)) = self
            .space
            .alloc_survivor_chunk(self.tls.0, age, need, chunk)
        else {
            return false;
        };
        t.cursor = start;
        t.limit = end;
        true
    }
}

impl<VM: VMBinding> PolicyCopyContext for RegionCopyContext<VM> {
    type VM = VM;

    fn prepare(&mut self) {
        self.tlabs.iter_mut().for_each(|t| *t = Tlab::default());
    }

    fn release(&mut self) {
        use std::sync::atomic::Ordering;
        for (age, t) in self.tlabs.iter_mut().enumerate() {
            if !t.cursor.is_zero()
                && !self
                    .space
                    .return_survivor_tail(age as u8, t.cursor, t.limit)
            {
                self.discarded += t.limit - t.cursor;
            }
            *t = Tlab::default();
        }
        let mut copied = 0;
        for (age, n) in self.copied_by_age.iter_mut().enumerate() {
            if *n > 0 {
                self.space.survived_by_age[age].fetch_add(*n, Ordering::Relaxed);
                copied += *n;
                *n = 0;
            }
        }
        self.space.copied_bytes.fetch_add(copied, Ordering::Relaxed);
        self.space
            .discarded_bytes
            .fetch_add(std::mem::take(&mut self.discarded), Ordering::Relaxed);
    }

    fn alloc_copy(
        &mut self,
        original: ObjectReference,
        bytes: usize,
        align: usize,
        offset: usize,
    ) -> Address {
        let age = Region::containing(original).age();
        self.copied_by_age[age as usize] += bytes;
        let t = &mut self.tlabs[age as usize];
        let result = align_allocation_no_fill::<VM>(t.cursor, align, offset);
        debug_assert!(
            result + bytes <= t.limit,
            "RegionCopyContext::reserve was not called"
        );
        debug_assert!(
            result.is_aligned_to(VM::MIN_ALIGNMENT),
            "misaligned copy destination {result}"
        );
        fill_alignment_gap::<VM>(t.cursor, result);
        t.cursor = result + bytes;
        result
    }

    fn post_copy(&mut self, _obj: ObjectReference, _bytes: usize) {}
}
