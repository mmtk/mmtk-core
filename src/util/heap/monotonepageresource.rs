use super::decommit::{
    decommit_page_range, is_cancelled, now_nanos, DecommitResult, RETRY_BACKOFF_NS,
};
use super::layout::vm_layout::{BYTES_IN_CHUNK, PAGES_IN_CHUNK};
use crate::policy::space::required_chunks;
use crate::util::address::Address;
use crate::util::constants::BYTES_IN_PAGE;
use crate::util::conversions::*;
use std::ops::Range;
use std::sync::{Mutex, MutexGuard};

use crate::util::alloc::embedded_meta_data::*;
use crate::util::heap::layout::vm_layout::LOG_BYTES_IN_CHUNK;
use crate::util::heap::pageresource::CommonPageResource;
use crate::util::opaque_pointer::*;

use super::layout::VMMap;
use super::pageresource::{PRAllocFail, PRAllocResult};
use super::PageResource;
use crate::util::heap::space_descriptor::SpaceDescriptor;
use crate::vm::VMBinding;
use std::marker::PhantomData;

pub struct MonotonePageResource<VM: VMBinding> {
    common: CommonPageResource,
    sync: Mutex<MonotonePageResourceSync>,
    _p: PhantomData<VM>,
}

struct MonotonePageResourceSync {
    /** Pointer to the next block to be allocated. */
    cursor: Address,
    /** The limit of the currently allocated address space. */
    sentinel: Address,
    /** Base address of the current chunk of addresses */
    current_chunk: Address,
    conditional: MonotonePageResourceConditional,
}

pub enum MonotonePageResourceConditional {
    Contiguous {
        start: Address,
        /** Current frontier of zeroing, in a separate zeroing thread */
        zeroing_cursor: Address,
        /** Current limit of zeroing.  If zeroingCursor < zeroingSentinel, zeroing is still happening. */
        zeroing_sentinel: Address,
        /// Highest cursor address with physically committed backing pages.
        committed_hwm: Address,
        /// Highest cursor reached during the active idle-decay window (`[idle_floor, committed_hwm)`
        /// has remained completely unused since `idle_since_ns`).
        idle_floor: Address,
        /// Start timestamp of the active idle-decay window (`0` = none).
        idle_since_ns: u64,
    },
    Discontiguous,
}
impl<VM: VMBinding> PageResource<VM> for MonotonePageResource<VM> {
    fn common(&self) -> &CommonPageResource {
        &self.common
    }
    fn common_mut(&mut self) -> &mut CommonPageResource {
        &mut self.common
    }

    fn reserve_pages(&self, pages: usize) -> usize {
        self.common().accounting.reserve(pages);
        pages
    }

    fn get_available_physical_pages(&self) -> usize {
        let sync = self.sync.lock().unwrap();
        let mut rtn = bytes_to_pages_up(sync.sentinel - sync.cursor);
        if !self.common.contiguous {
            rtn += self.common.vm_map.get_available_discontiguous_chunks() * PAGES_IN_CHUNK;
        }
        rtn
    }

    fn alloc_pages(
        &self,
        space_descriptor: SpaceDescriptor,
        reserved_pages: usize,
        required_pages: usize,
        tls: VMThread,
    ) -> Result<PRAllocResult, PRAllocFail> {
        debug!(
            "In MonotonePageResource, reserved_pages = {}, required_pages = {}",
            reserved_pages, required_pages
        );
        let mut new_chunk = false;
        let mut sync = self.sync.lock().unwrap();
        let mut rtn = sync.cursor;
        debug!(
            "cursor = {}, sentinel = {}, current_chunk = {}",
            sync.cursor, sync.sentinel, sync.current_chunk
        );

        if cfg!(debug_assertions) {
            /*
             * Cursor should always be zero, or somewhere in the current chunk.  If we have just
             * allocated exactly enough pages to exhaust the current chunk, then cursor can point
             * to the next chunk.
             */
            if sync.current_chunk > sync.cursor
                || (chunk_align_down(sync.cursor) != sync.current_chunk
                    && chunk_align_down(sync.cursor) != sync.current_chunk + BYTES_IN_CHUNK)
            {
                self.log_chunk_fields(space_descriptor, "MonotonePageResource.alloc_pages:fail");
            }
            assert!(sync.current_chunk <= sync.cursor);
            assert!(
                sync.cursor.is_zero()
                    || chunk_align_down(sync.cursor) == sync.current_chunk
                    || chunk_align_down(sync.cursor) == (sync.current_chunk + BYTES_IN_CHUNK)
            );
        }

        let bytes = pages_to_bytes(required_pages);
        debug!("bytes={}", bytes);
        let mut tmp = sync.cursor + bytes;
        debug!("tmp={:?}", tmp);

        if !self.common().contiguous && tmp > sync.sentinel {
            /* we're out of virtual memory within our discontiguous region, so ask for more */
            let required_chunks = required_chunks(required_pages);
            sync.current_chunk =
                self.common
                    .grow_discontiguous_space(space_descriptor, required_chunks, None); // Returns zero on failure
            sync.cursor = sync.current_chunk;
            sync.sentinel = sync.cursor
                + if sync.current_chunk.is_zero() {
                    0
                } else {
                    required_chunks << LOG_BYTES_IN_CHUNK
                };
            //println!("{} {}->{}", self.common.space.unwrap().get_name(), sync.cursor, sync.sentinel);
            rtn = sync.cursor;
            tmp = sync.cursor + bytes;
            new_chunk = true;
        }

        debug_assert!(rtn >= sync.cursor && rtn < sync.cursor + bytes);
        if tmp > sync.sentinel {
            //debug!("tmp={:?} > sync.sentinel={:?}", tmp, sync.sentinel);
            Result::Err(PRAllocFail)
        } else {
            //debug!("tmp={:?} <= sync.sentinel={:?}", tmp, sync.sentinel);
            sync.cursor = tmp;
            debug!("update cursor = {}", tmp);

            if let MonotonePageResourceConditional::Contiguous {
                committed_hwm,
                idle_floor,
                idle_since_ns,
                ..
            } = &mut sync.conditional
            {
                if tmp > *committed_hwm {
                    *committed_hwm = tmp;
                }
                if *idle_since_ns != 0 {
                    if tmp > *idle_floor {
                        *idle_floor = tmp;
                    }
                    if *idle_floor >= *committed_hwm {
                        *idle_since_ns = 0;
                    }
                }
            }

            /* In a contiguous space we can bump along into the next chunk, so preserve the currentChunk invariant */
            if self.common().contiguous && chunk_align_down(sync.cursor) != sync.current_chunk {
                debug_assert!(
                    chunk_align_down(sync.cursor) > sync.current_chunk,
                    "Not monotonic.  chunk_align_down(sync.cursor): {}, sync.current_chunk: {}",
                    chunk_align_down(sync.cursor),
                    sync.current_chunk,
                );
                sync.current_chunk = chunk_align_down(sync.cursor);
            }
            self.commit_pages(reserved_pages, required_pages, tls);

            Result::Ok(PRAllocResult {
                start: rtn,
                pages: required_pages,
                new_chunk,
            })
        }
    }

    fn decommit_idle_pages(
        &self,
        now_ns: u64,
        delay_ns: u64,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> DecommitResult {
        if is_cancelled(cancel) {
            return DecommitResult::empty();
        }
        let mut sync = self.sync.lock().unwrap();
        let cursor = sync.cursor;
        let MonotonePageResourceConditional::Contiguous {
            committed_hwm,
            idle_floor,
            idle_since_ns,
            ..
        } = &mut sync.conditional
        else {
            return DecommitResult::empty();
        };

        if *committed_hwm <= cursor {
            *idle_since_ns = 0;
            return DecommitResult::empty();
        }
        if delay_ns == 0 {
            return match decommit_page_range(cursor, *committed_hwm - cursor) {
                Ok(decommitted) => {
                    *committed_hwm = cursor;
                    *idle_floor = cursor;
                    *idle_since_ns = 0;
                    DecommitResult {
                        decommitted_bytes: decommitted,
                        pending_bytes: 0,
                        next_eligible_in_ns: u64::MAX,
                    }
                }
                Err(_) => {
                    *idle_floor = cursor;
                    *idle_since_ns = now_ns;
                    DecommitResult {
                        decommitted_bytes: 0,
                        pending_bytes: *committed_hwm - cursor,
                        next_eligible_in_ns: RETRY_BACKOFF_NS,
                    }
                }
            };
        }
        if *idle_since_ns == 0 || *committed_hwm <= *idle_floor {
            *idle_floor = cursor;
            *idle_since_ns = now_ns;
            return DecommitResult {
                decommitted_bytes: 0,
                pending_bytes: *committed_hwm - *idle_floor,
                next_eligible_in_ns: delay_ns,
            };
        }

        let elapsed = now_ns.saturating_sub(*idle_since_ns);
        if elapsed >= delay_ns {
            match decommit_page_range(*idle_floor, *committed_hwm - *idle_floor) {
                Ok(decommitted) => {
                    *committed_hwm = *idle_floor;
                    if *committed_hwm > cursor {
                        *idle_floor = cursor;
                        *idle_since_ns = now_ns;
                        DecommitResult {
                            decommitted_bytes: decommitted,
                            pending_bytes: *committed_hwm - *idle_floor,
                            next_eligible_in_ns: delay_ns,
                        }
                    } else {
                        *idle_since_ns = 0;
                        DecommitResult {
                            decommitted_bytes: decommitted,
                            pending_bytes: 0,
                            next_eligible_in_ns: u64::MAX,
                        }
                    }
                }
                Err(_) => {
                    *idle_since_ns = now_ns;
                    DecommitResult {
                        decommitted_bytes: 0,
                        pending_bytes: *committed_hwm - *idle_floor,
                        next_eligible_in_ns: delay_ns.max(RETRY_BACKOFF_NS),
                    }
                }
            }
        } else {
            DecommitResult {
                decommitted_bytes: 0,
                pending_bytes: *committed_hwm - *idle_floor,
                next_eligible_in_ns: delay_ns - elapsed,
            }
        }
    }
}

impl<VM: VMBinding> MonotonePageResource<VM> {
    pub fn new_contiguous(start: Address, bytes: usize, vm_map: &'static dyn VMMap) -> Self {
        let sentinel = start + bytes;

        MonotonePageResource {
            common: CommonPageResource::new(true, cfg!(target_pointer_width = "64"), vm_map),
            sync: Mutex::new(MonotonePageResourceSync {
                cursor: start,
                current_chunk: chunk_align_down(start),
                sentinel,
                conditional: MonotonePageResourceConditional::Contiguous {
                    start,
                    zeroing_cursor: sentinel,
                    zeroing_sentinel: start,
                    committed_hwm: start,
                    idle_floor: start,
                    idle_since_ns: 0,
                },
            }),
            _p: PhantomData,
        }
    }

    pub fn new_discontiguous(vm_map: &'static dyn VMMap) -> Self {
        MonotonePageResource {
            common: CommonPageResource::new(false, true, vm_map),
            sync: Mutex::new(MonotonePageResourceSync {
                cursor: unsafe { Address::zero() },
                current_chunk: unsafe { Address::zero() },
                sentinel: unsafe { Address::zero() },
                conditional: MonotonePageResourceConditional::Discontiguous,
            }),
            _p: PhantomData,
        }
    }

    /// Get highwater mark of current monotone space.
    pub fn cursor(&self) -> Address {
        self.sync.lock().unwrap().cursor
    }

    fn log_chunk_fields(&self, space_descriptor: SpaceDescriptor, site: &str) {
        let sync = self.sync.lock().unwrap();
        debug!(
            "[{:?}]{}: cursor={}, current_chunk={}, delta={}",
            space_descriptor,
            site,
            sync.cursor,
            sync.current_chunk,
            sync.cursor - sync.current_chunk
        );
    }

    fn get_region_start(addr: Address) -> Address {
        addr.align_down(BYTES_IN_REGION)
    }

    /// # Safety
    /// TODO: I am not sure why this is unsafe.
    pub unsafe fn reset(&self) {
        let mut guard = self.sync.lock().unwrap();
        self.common().accounting.reset();
        self.release_pages(&mut guard);
        drop(guard);
    }

    pub unsafe fn get_current_chunk(&self) -> Address {
        let guard = self.sync.lock().unwrap();
        guard.current_chunk
    }

    /*/**
    * Release all pages associated with this page resource, optionally
    * zeroing on release and optionally memory protecting on release.
    */
     @Inline
     private void releasePages() {
     if (contiguous) {
     // TODO: We will perform unnecessary zeroing if the nursery size has decreased.
     if (zeroConcurrent) {
     // Wait for current zeroing to finish.
     while (zeroingCursor.LT(zeroingSentinel)) { }
     }
     // Reset zeroing region.
     if (cursor.GT(zeroingSentinel)) {
     zeroingSentinel = cursor;
     }
     zeroingCursor = start;
     cursor = start;
     currentChunk = Conversions.chunkAlign(start, true);
     } else { /* Not contiguous */
     if (!cursor.isZero()) {
     do {
     Extent bytes = cursor.diff(currentChunk).toWord().toExtent();
     releasePages(currentChunk, bytes);
     } while (moveToNextChunk());

     currentChunk = Address.zero();
     sentinel = Address.zero();
     cursor = Address.zero();
     space.releaseAllChunks();
     }
     }
     }*/

    // top might be Address::ZERO
    pub fn reset_cursor(&self, mut top: Address) {
        if self.common.contiguous {
            let mut guard = self.sync.lock().unwrap();
            let space_start = match guard.conditional {
                MonotonePageResourceConditional::Contiguous { start, .. } => start,
                _ => unreachable!(),
            };
            if top.is_zero() {
                top = space_start;
            }
            let cursor = top.align_up(crate::util::constants::BYTES_IN_PAGE);
            let chunk = chunk_align_down(top);
            let pages = bytes_to_pages_up(top - space_start);
            self.common.accounting.reset();
            self.common.accounting.reserve_and_commit(pages);
            guard.current_chunk = chunk;
            guard.cursor = cursor;
            if let MonotonePageResourceConditional::Contiguous {
                committed_hwm,
                idle_floor,
                idle_since_ns,
                ..
            } = &mut guard.conditional
            {
                if *committed_hwm > cursor && *idle_since_ns == 0 {
                    *idle_floor = cursor;
                    *idle_since_ns = now_nanos();
                }
            }
        } else {
            let mut chunk_start = self.common.get_head_discontiguous_region();
            let mut release_regions = false;
            let mut live_size = 0;
            while !chunk_start.is_zero() {
                let chunk_end = chunk_start
                    + (self.common.vm_map.get_contiguous_region_chunks(chunk_start)
                        << LOG_BYTES_IN_CHUNK);
                let next_chunk_start = self.common.vm_map.get_next_contiguous_region(chunk_start);
                if top.is_zero() {
                    top = chunk_start;
                }
                if top >= chunk_start && top < chunk_end {
                    // This is the last live chunk
                    debug_assert!(!release_regions);
                    let mut guard = self.sync.lock().unwrap();
                    guard.current_chunk = chunk_start;
                    guard.sentinel = chunk_end;
                    guard.cursor = top.align_up(BYTES_IN_PAGE);
                    live_size += top - chunk_start;
                    // Release all the remaining regions
                    release_regions = true;
                } else if release_regions {
                    // release this region
                    self.common.release_discontiguous_chunks(chunk_start);
                } else {
                    // keep this live region
                    live_size += chunk_end - chunk_start;
                }
                chunk_start = next_chunk_start;
            }
            let pages = bytes_to_pages_up(live_size);
            self.common.accounting.reset();
            self.common.accounting.reserve_and_commit(pages);
        }
    }

    unsafe fn release_pages(&self, guard: &mut MutexGuard<MonotonePageResourceSync>) {
        // TODO: concurrent zeroing
        if self.common().contiguous {
            let start = match guard.conditional {
                MonotonePageResourceConditional::Contiguous { start, .. } => start,
                _ => unreachable!(),
            };
            guard.cursor = start;
            guard.current_chunk = start;
            if let MonotonePageResourceConditional::Contiguous {
                committed_hwm,
                idle_floor,
                idle_since_ns,
                ..
            } = &mut guard.conditional
            {
                if *committed_hwm > start && *idle_since_ns == 0 {
                    *idle_floor = start;
                    *idle_since_ns = now_nanos();
                }
            }
        } else if !guard.cursor.is_zero() {
            let bytes = guard.cursor - guard.current_chunk;
            self.release_pages_extent(guard.current_chunk, bytes);
            while self.move_to_next_chunk(guard) {
                let bytes = guard.cursor - guard.current_chunk;
                self.release_pages_extent(guard.current_chunk, bytes);
            }

            guard.current_chunk = Address::zero();
            guard.sentinel = Address::zero();
            guard.cursor = Address::zero();
            self.common.release_all_chunks();
        }
    }

    /// Iterate over all contiguous memory regions in this space.
    /// For contiguous space, this iterator should yield only once, and returning a contiguous memory region covering the whole space.
    pub fn iterate_allocated_regions(&self) -> impl Iterator<Item = (Address, usize)> + '_ {
        struct Iter<'a, VM: VMBinding> {
            pr: &'a MonotonePageResource<VM>,
            contiguous_space: Option<Range<Address>>,
            discontiguous_start: Address,
        }
        impl<VM: VMBinding> Iterator for Iter<'_, VM> {
            type Item = (Address, usize);
            fn next(&mut self) -> Option<Self::Item> {
                if let Some(range) = self.contiguous_space.take() {
                    Some((range.start, range.end - range.start))
                } else if self.discontiguous_start.is_zero() {
                    None
                } else {
                    let start = self.discontiguous_start;
                    self.discontiguous_start = self.pr.vm_map().get_next_contiguous_region(start);

                    let contiguous_region_size = self.pr.vm_map().get_contiguous_region_size(start);
                    let cursor = self.pr.cursor();
                    let size = if start < cursor && cursor < start + contiguous_region_size {
                        // If the current cursor is within the current discontiguous region,
                        // then return the size till the cursor.
                        // This is sufficient for sweeping the memory and clearing side metadata.
                        // Note that if cursor == start,
                        // it means the cursor is at the end of the previous chunk.
                        cursor - start
                    } else {
                        contiguous_region_size
                    };
                    Some((start, size))
                }
            }
        }
        let sync = self.sync.lock().unwrap();
        match sync.conditional {
            MonotonePageResourceConditional::Contiguous { start, .. } => {
                let cursor = sync.cursor.align_up(BYTES_IN_CHUNK);
                Iter {
                    pr: self,
                    contiguous_space: Some(start..cursor),
                    discontiguous_start: Address::ZERO,
                }
            }
            MonotonePageResourceConditional::Discontiguous => {
                let discontiguous_start = self.common.get_head_discontiguous_region();
                Iter {
                    pr: self,
                    contiguous_space: None,
                    discontiguous_start,
                }
            }
        }
    }

    fn release_pages_extent(&self, _first: Address, bytes: usize) {
        let pages = crate::util::conversions::bytes_to_pages_up(bytes);
        debug_assert!(bytes == crate::util::conversions::pages_to_bytes(pages));
        // FIXME ZERO_PAGES_ON_RELEASE
        // FIXME Options.protectOnRelease
        // FIXME VM.events.tracePageReleased
    }

    fn move_to_next_chunk(&self, guard: &mut MutexGuard<MonotonePageResourceSync>) -> bool {
        guard.current_chunk = self
            .vm_map()
            .get_next_contiguous_region(guard.current_chunk);
        if guard.current_chunk.is_zero() {
            false
        } else {
            guard.cursor = guard.current_chunk
                + self
                    .vm_map()
                    .get_contiguous_region_size(guard.current_chunk);
            true
        }
    }
}
