use crate::util::constants::BYTES_IN_PAGE;
use crate::util::heap::decommit::{
    decommit_page_range, is_cancelled, now_nanos, DecommitResult, RETRY_BACKOFF_NS,
};
use crate::util::heap::layout::VMMap;
use crate::util::heap::pageresource::{CommonPageResource, PRAllocFail, PRAllocResult};
use crate::util::heap::space_descriptor::SpaceDescriptor;
use crate::util::heap::{MonotonePageResource, PageResource};
use crate::util::linear_scan::Region;
use crate::util::object_enum::ObjectEnumerator;
use crate::util::Address;
use crate::util::VMThread;
use crate::vm::VMBinding;
use atomic::Atomic;
use std::sync::atomic::Ordering;
use std::sync::RwLock;

/// A region in a [`RegionPageResource`] and its allocation cursor.
pub struct AllocatedRegion<R: Region> {
    pub region: R,
    cursor: Atomic<Address>,
    committed_hwm: Atomic<Address>,
    idle_floor: Atomic<Address>,
    idle_since_ns: std::sync::atomic::AtomicU64,
}

impl<R: Region> AllocatedRegion<R> {
    pub fn cursor(&self) -> Address {
        self.cursor.load(Ordering::Relaxed)
    }

    fn set_cursor(&self, a: Address) {
        self.cursor.store(a, Ordering::Relaxed);
    }
}

struct Sync<R: Region> {
    all_regions: Vec<AllocatedRegion<R>>,
    next_region: usize,
}

/// A [`PageResource`] which allocates pages from a region-structured heap.
/// We assume that allocations are much smaller than regions, as we
/// scan linearly over all regions to allocate, and do not revisit regions
/// before a garbage collection cycle.
pub struct RegionPageResource<VM: VMBinding, R: Region> {
    mpr: MonotonePageResource<VM>,
    sync: RwLock<Sync<R>>,
}

impl<VM: VMBinding, R: Region + 'static> PageResource<VM> for RegionPageResource<VM, R> {
    fn common(&self) -> &CommonPageResource {
        self.mpr.common()
    }

    fn common_mut(&mut self) -> &mut CommonPageResource {
        self.mpr.common_mut()
    }

    fn update_discontiguous_start(&mut self, start: Address) {
        self.mpr.update_discontiguous_start(start)
    }

    fn alloc_pages(
        &self,
        space_descriptor: SpaceDescriptor,
        reserved_pages: usize,
        required_pages: usize,
        tls: VMThread,
    ) -> Result<PRAllocResult, PRAllocFail> {
        assert!(reserved_pages <= Self::REGION_PAGES);
        assert!(required_pages <= reserved_pages);
        self.alloc(space_descriptor, reserved_pages, required_pages, tls)
    }

    fn get_available_physical_pages(&self) -> usize {
        self.mpr.get_available_physical_pages()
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
        let mut res = self.mpr.decommit_idle_pages(now_ns, delay_ns, cancel);
        // Write lock is required for mutual exclusion against concurrent `decommit_idle_pages`
        // callers and `reset_cursor` inside `with_regions`/`enumerate_regions` read guards.
        #[allow(clippy::readonly_write_lock)]
        let sync = self.sync.write().unwrap();
        for alloc in sync.all_regions.iter() {
            if is_cancelled(cancel) {
                break;
            }
            let cursor = alloc.cursor();
            let hwm = alloc.committed_hwm.load(Ordering::Relaxed);
            if hwm <= cursor {
                alloc.idle_since_ns.store(0, Ordering::Relaxed);
                continue;
            }
            if delay_ns == 0 {
                match decommit_page_range(cursor, hwm - cursor) {
                    Ok(n) => {
                        res.decommitted_bytes = res.decommitted_bytes.saturating_add(n);
                        alloc.committed_hwm.store(cursor, Ordering::Relaxed);
                        alloc.idle_floor.store(cursor, Ordering::Relaxed);
                        alloc.idle_since_ns.store(0, Ordering::Relaxed);
                    }
                    Err(_) => {
                        alloc.idle_floor.store(cursor, Ordering::Relaxed);
                        alloc.idle_since_ns.store(now_ns, Ordering::Relaxed);
                        res.pending_bytes = res.pending_bytes.saturating_add(hwm - cursor);
                        if RETRY_BACKOFF_NS < res.next_eligible_in_ns {
                            res.next_eligible_in_ns = RETRY_BACKOFF_NS;
                        }
                    }
                }
                continue;
            }
            let mut since = alloc.idle_since_ns.load(Ordering::Relaxed);
            let mut floor = alloc.idle_floor.load(Ordering::Relaxed);
            if since == 0 || hwm <= floor {
                floor = cursor;
                since = now_ns;
                alloc.idle_floor.store(floor, Ordering::Relaxed);
                alloc.idle_since_ns.store(since, Ordering::Relaxed);
                res.pending_bytes = res.pending_bytes.saturating_add(hwm - floor);
                if delay_ns < res.next_eligible_in_ns {
                    res.next_eligible_in_ns = delay_ns;
                }
                continue;
            }
            let elapsed = now_ns.saturating_sub(since);
            if elapsed >= delay_ns {
                match decommit_page_range(floor, hwm - floor) {
                    Ok(n) => {
                        res.decommitted_bytes = res.decommitted_bytes.saturating_add(n);
                        alloc.committed_hwm.store(floor, Ordering::Relaxed);
                        if floor > cursor {
                            alloc.idle_floor.store(cursor, Ordering::Relaxed);
                            alloc.idle_since_ns.store(now_ns, Ordering::Relaxed);
                            res.pending_bytes = res.pending_bytes.saturating_add(floor - cursor);
                            if delay_ns < res.next_eligible_in_ns {
                                res.next_eligible_in_ns = delay_ns;
                            }
                        } else {
                            alloc.idle_since_ns.store(0, Ordering::Relaxed);
                        }
                    }
                    Err(_) => {
                        alloc.idle_since_ns.store(now_ns, Ordering::Relaxed);
                        res.pending_bytes = res.pending_bytes.saturating_add(hwm - floor);
                        let backoff = delay_ns.max(RETRY_BACKOFF_NS);
                        if backoff < res.next_eligible_in_ns {
                            res.next_eligible_in_ns = backoff;
                        }
                    }
                }
            } else {
                res.pending_bytes = res.pending_bytes.saturating_add(hwm - floor);
                let rem = delay_ns - elapsed;
                if rem < res.next_eligible_in_ns {
                    res.next_eligible_in_ns = rem;
                }
            }
        }
        res
    }
}

impl<VM: VMBinding, R: Region + 'static> RegionPageResource<VM, R> {
    const REGION_PAGES: usize = R::BYTES / BYTES_IN_PAGE;

    pub fn new_contiguous(start: Address, bytes: usize, vm_map: &'static dyn VMMap) -> Self {
        Self::new(MonotonePageResource::new_contiguous(start, bytes, vm_map))
    }

    pub fn new_discontiguous(vm_map: &'static dyn VMMap) -> Self {
        Self::new(MonotonePageResource::new_discontiguous(vm_map))
    }

    fn new(mpr: MonotonePageResource<VM>) -> Self {
        Self {
            mpr,
            sync: RwLock::new(Sync {
                all_regions: vec![],
                next_region: 0,
            }),
        }
    }

    fn alloc(
        &self,
        space_descriptor: SpaceDescriptor,
        reserved_pages: usize,
        required_pages: usize,
        tls: VMThread,
    ) -> Result<PRAllocResult, PRAllocFail> {
        let mut b = self.sync.write().unwrap();
        let succeed = |start: Address, new_chunk: bool| {
            Result::Ok(PRAllocResult {
                start,
                pages: required_pages,
                new_chunk,
            })
        };
        let bytes = reserved_pages * BYTES_IN_PAGE;
        // First try to reuse a region.
        while b.next_region < b.all_regions.len() {
            let cursor = b.next_region;
            if let Option::Some(address) =
                self.allocate_from_region(&mut b.all_regions[cursor], bytes)
            {
                self.commit_pages(reserved_pages, required_pages, tls);
                return succeed(address, false);
            }
            b.next_region += 1;
        }
        // Else allocate a new region.
        let PRAllocResult {
            start, new_chunk, ..
        } = self.mpr.alloc_pages(
            space_descriptor,
            Self::REGION_PAGES,
            Self::REGION_PAGES,
            tls,
        )?;
        b.all_regions.push(AllocatedRegion {
            region: R::from_aligned_address(start),
            cursor: Atomic::<Address>::new(start),
            committed_hwm: Atomic::<Address>::new(start),
            idle_floor: Atomic::<Address>::new(start),
            idle_since_ns: std::sync::atomic::AtomicU64::new(0),
        });
        let cursor = b.next_region;
        succeed(
            self.allocate_from_region(&mut b.all_regions[cursor], bytes)
                .unwrap(),
            new_chunk,
        )
    }

    fn allocate_from_region(
        &self,
        alloc: &mut AllocatedRegion<R>,
        bytes: usize,
    ) -> Option<Address> {
        let free = alloc.cursor();
        let next = free + bytes;
        if next > alloc.region.end() {
            Option::None
        } else {
            alloc.set_cursor(next);
            let hwm = alloc.committed_hwm.load(Ordering::Relaxed);
            if next > hwm {
                alloc.committed_hwm.store(next, Ordering::Relaxed);
            }
            if alloc.idle_since_ns.load(Ordering::Relaxed) != 0 {
                let floor = alloc.idle_floor.load(Ordering::Relaxed);
                if next > floor {
                    alloc.idle_floor.store(next, Ordering::Relaxed);
                }
                if next >= hwm {
                    alloc.idle_since_ns.store(0, Ordering::Relaxed);
                }
            }
            Option::Some(free)
        }
    }

    /// Reset the allocation cursor for one region.
    pub fn reset_cursor(&self, alloc: &AllocatedRegion<R>, address: Address) {
        let old = alloc.cursor();
        let new = address.align_up(BYTES_IN_PAGE);
        let pages = (old - new) / BYTES_IN_PAGE;
        self.common().accounting.release(pages);
        alloc.set_cursor(new);
        let hwm = alloc.committed_hwm.load(Ordering::Relaxed);
        if hwm > new && alloc.idle_since_ns.load(Ordering::Relaxed) == 0 {
            alloc.idle_floor.store(new, Ordering::Relaxed);
            alloc.idle_since_ns.store(now_nanos(), Ordering::Relaxed);
        }
    }

    /// Reset the allocator state after a collection, so that the allocator will
    /// revisit regions which the garbage collector has compacted.
    pub fn reset_allocator(&self) {
        self.sync.write().unwrap().next_region = 0;
    }

    pub fn enumerate(&self, enumerator: &mut dyn ObjectEnumerator) {
        let sync = self.sync.read().unwrap();
        for alloc in sync.all_regions.iter() {
            enumerator.visit_address_range(alloc.region.start(), alloc.cursor());
        }
    }

    pub fn with_regions<T>(&self, f: &mut impl FnMut(&Vec<AllocatedRegion<R>>) -> T) -> T {
        let sync = self.sync.read().unwrap();
        f(&sync.all_regions)
    }

    pub fn enumerate_regions(&self, enumerator: &mut impl FnMut(&AllocatedRegion<R>)) {
        let sync = self.sync.read().unwrap();
        for alloc in sync.all_regions.iter() {
            enumerator(alloc);
        }
    }
}
