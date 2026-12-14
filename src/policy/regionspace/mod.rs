//! [`RegionSpace`] divides memory into regions of [`REGION_BYTES`]. Region state, age and liveness
//! are in side metadata.

pub mod cards;
pub mod copy_context;
pub mod destinations;
pub mod rscl;

use crate::plan::ObjectQueue;
use crate::policy::gc_work::TraceKind;
use crate::policy::sft::{GCWorkerMutRef, SFT};
use crate::policy::space::{CommonSpace, Space};
use crate::scheduler::{GCWorkScheduler, GCWorker};
use crate::util::alloc::allocator::AllocationOptions;
use crate::util::constants::LOG_BYTES_IN_PAGE;
use crate::util::copy::CopySemantics;
use crate::util::heap::chunk_map::{Chunk, ChunkMap};
use crate::util::heap::{BlockPageResource, PageResource};
use crate::util::linear_scan::Region as RegionTrait;
use crate::util::metadata::side_metadata::spec_defs::*;
use crate::util::metadata::{self, MetadataSpec};
use crate::util::object_enum::{self, ObjectEnumerator};
use crate::util::object_forwarding;
use crate::util::{Address, ObjectReference, VMThread};
use crate::vm::{ActivePlan, ObjectModel, VMBinding};
use atomic::Atomic;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// 512-byte cards.
pub const LOG_BYTES_IN_CARD: usize = 9;
/// 1 MiB regions.
pub const LOG_BYTES_IN_REGION: usize = 20;

pub const REGION_BYTES: usize = 1 << LOG_BYTES_IN_REGION;

/// Space name, used by [`cards::in_collection_set`].
pub const REGION_SPACE_NAME: &str = "regions";

/// Trace kinds.
#[allow(dead_code)]
pub const TRACE_KIND_PGC: TraceKind = 0;
pub const TRACE_KIND_GMP: TraceKind = 1;

/// !!TEST ONLY!!
/// This many PGCs get only two survivor regions.
pub(crate) static TEST_CAPPED_PGCS: AtomicUsize = AtomicUsize::new(0);

/// Larger objects go to the large object space.
pub const MAX_REGION_OBJECT_SIZE: usize = (1 << LOG_BYTES_IN_REGION) / 4;

#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialOrd, PartialEq, Eq, Hash)]
pub struct Region(Address);

impl RegionTrait for Region {
    const LOG_BYTES: usize = LOG_BYTES_IN_REGION;
    #[inline(always)]
    fn from_aligned_address(address: Address) -> Self {
        debug_assert!(address.is_aligned_to(Self::BYTES));
        Region(address)
    }
    #[inline(always)]
    fn start(&self) -> Address {
        self.0
    }
}

impl object_enum::BlockMayHaveObjects for Region {
    fn may_have_objects(&self) -> bool {
        self.state() != RegionState::Free
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegionState {
    Free = 0,
    /// Allocated by mutators since the last GC.
    Nursery = 1,
    /// Holds copies of the current GC. Becomes `Old` afterwards.
    Survivor = 2,
    Old = 3,
}

impl From<u8> for RegionState {
    fn from(v: u8) -> Self {
        match v {
            0 => RegionState::Free,
            1 => RegionState::Nursery,
            2 => RegionState::Survivor,
            3 => RegionState::Old,
            _ => unreachable!("bad region state {v}"),
        }
    }
}

/// Region flags.
pub mod flags {
    /// In the collection set.
    pub const IN_CS: u8 = 1;
    /// Has objects marked in place, so the region is kept.
    pub const MARKED_IN_PLACE: u8 = 2;
    /// Created during a GMP, so implicitly live for it.
    pub const GMP_ALLOCATED: u8 = 4;
    /// Live bytes are measured.
    pub const LIVE_KNOWN: u8 = 8;
    /// Collected, but marked in place instead of evacuated.
    pub const NO_EVACUATE: u8 = 16;
    /// Defragmentation candidate.
    pub const DEFRAG_TARGET: u8 = 32;
    /// The RSCL overflowed and is incomplete.
    pub const RS_OVERFLOWED: u8 = 64;
    /// The running GMP rebuilds the RSCL.
    pub const RS_REBUILDING: u8 = 128;
}

impl Region {
    pub const PAGES: usize = 1 << (LOG_BYTES_IN_REGION - LOG_BYTES_IN_PAGE as usize);

    #[inline(always)]
    pub fn containing(object: ObjectReference) -> Self {
        Self::from_unaligned_address(object.to_raw_address())
    }
    #[inline(always)]
    pub fn state(&self) -> RegionState {
        REGIONAL_REGION_STATE
            .load_atomic::<u8>(self.start(), Ordering::SeqCst)
            .into()
    }
    pub fn set_state(&self, s: RegionState) {
        REGIONAL_REGION_STATE.store_atomic::<u8>(self.start(), s as u8, Ordering::SeqCst);
    }
    #[inline(always)]
    pub fn age(&self) -> u8 {
        REGIONAL_REGION_AGE.load_atomic::<u8>(self.start(), Ordering::Relaxed)
    }
    pub fn set_age(&self, age: u8) {
        REGIONAL_REGION_AGE.store_atomic::<u8>(self.start(), age, Ordering::Relaxed);
    }
    #[inline(always)]
    pub fn has_flag(&self, f: u8) -> bool {
        REGIONAL_REGION_FLAGS.load_atomic::<u8>(self.start(), Ordering::Relaxed) & f != 0
    }
    pub fn set_flag(&self, f: u8) {
        REGIONAL_REGION_FLAGS.fetch_or_atomic::<u8>(self.start(), f, Ordering::SeqCst);
    }
    pub fn clear_flag(&self, f: u8) {
        REGIONAL_REGION_FLAGS.fetch_and_atomic::<u8>(self.start(), !f, Ordering::SeqCst);
    }
    pub fn live_bytes(&self) -> usize {
        REGIONAL_REGION_LIVE.load_atomic::<usize>(self.start(), Ordering::Relaxed)
    }
    pub fn set_live_bytes(&self, v: usize) {
        REGIONAL_REGION_LIVE.store_atomic::<usize>(self.start(), v, Ordering::Relaxed);
    }
    pub fn add_live_bytes(&self, v: usize) {
        REGIONAL_REGION_LIVE.fetch_add_atomic::<usize>(self.start(), v, Ordering::Relaxed);
    }
    /// Last measured live bytes plus later copies. Nursery regions count as full.
    pub fn measured_live_bytes(&self) -> usize {
        if self.state() == RegionState::Nursery {
            Region::BYTES
        } else {
            usize::min(self.live_bytes(), Region::BYTES)
        }
    }
    /// Estimated live bytes, decayed by the age's survival rate each PGC.
    pub fn projected_live_bytes(&self) -> usize {
        REGIONAL_REGION_PROJECTED.load_atomic::<usize>(self.start(), Ordering::Relaxed)
    }
    pub fn set_projected_live_bytes(&self, v: usize) {
        REGIONAL_REGION_PROJECTED.store_atomic::<usize>(self.start(), v, Ordering::Relaxed);
    }
    pub fn add_projected_live_bytes(&self, v: usize) {
        REGIONAL_REGION_PROJECTED.fetch_add_atomic::<usize>(self.start(), v, Ordering::Relaxed);
    }
    /// A PGC may collect the region because its RSCL is complete.
    pub fn rs_accurate(&self) -> bool {
        !self.has_flag(flags::RS_OVERFLOWED | flags::RS_REBUILDING)
    }
    /// Whether every PGC collects the region.
    pub fn is_young(&self, young_max_age: u8) -> bool {
        self.state() == RegionState::Nursery || self.age() <= young_max_age
    }
}

/// See [`Region::projected_live_bytes`].
pub const PROJECTED_UNINIT: usize = usize::MAX;

/// The running collection, which decides `SFT::is_live`.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, bytemuck::NoUninit)]
pub enum RegionPhase {
    Mutator = 0,
    /// Live if not collected, forwarded or marked in place.
    CopyForward = 1,
    /// Live if GMP-marked or `GMP_ALLOCATED`.
    GmpFinal = 2,
}

pub struct RegionSpace<VM: VMBinding> {
    common: CommonSpace<VM>,
    pr: BlockPageResource<VM, Region>,
    chunk_map: ChunkMap,
    #[allow(dead_code)]
    scheduler: Arc<GCWorkScheduler<VM>>,
    /// Shared nursery region `(cursor, limit)` for TLABs.
    nursery: Mutex<(Address, Address)>,
    /// Nursery regions taken since the last PGC.
    pub nursery_regions_since_taxation: AtomicUsize,
    /// Survivor regions of this GC.
    pub survivor_regions_this_gc: AtomicUsize,
    pub phase: Atomic<RegionPhase>,
    /// Set when copy-forward aborts.
    pub pgc_abort: AtomicBool,
    /// Copy budget in regions. Negative means abort.
    pub copy_budget_regions: AtomicIsize,
    /// New regions get `GMP_ALLOCATED`.
    pub gmp_active: AtomicBool,
    pub max_age: u8,
    /// Count live bytes, for global GCs.
    pub count_live_bytes: AtomicBool,
    /// Remembered-set card lists.
    pub rscl: rscl::RememberedSets,
    /// Aborted copy-forward GCs.
    pub abort_count: AtomicUsize,
    /// Surviving bytes of the collection set, by age.
    pub survived_by_age: Vec<AtomicUsize>,
    /// Bytes copied and wasted in this GC.
    pub copied_bytes: AtomicUsize,
    pub discarded_bytes: AtomicUsize,
    /// Bytes marked in place in this GC.
    pub in_place_bytes: AtomicUsize,
    /// Copy destinations.
    pub destinations: destinations::Destinations,
}

unsafe impl<VM: VMBinding> Sync for RegionSpace<VM> {}

impl<VM: VMBinding> SFT for RegionSpace<VM> {
    fn name(&self) -> &'static str {
        self.get_name()
    }

    fn get_forwarded_object(&self, object: ObjectReference) -> Option<ObjectReference> {
        // Weak processing can run during copying, so wait for the copy to finish or be abandoned.
        let status = object_forwarding::get_forwarding_status::<VM>(object);
        if !object_forwarding::state_is_forwarded_or_being_forwarded(status) {
            return None;
        }
        let new = object_forwarding::spin_and_get_forwarded_object::<VM>(object, status);
        (new != object).then_some(new)
    }

    fn is_live(&self, object: ObjectReference) -> bool {
        let r = Region::containing(object);
        match self.phase.load(Ordering::Relaxed) {
            RegionPhase::Mutator => true,
            RegionPhase::CopyForward => {
                !r.has_flag(flags::IN_CS)
                    // An object being copied is live too.
                    || object_forwarding::is_forwarded_or_being_forwarded::<VM>(object)
                    || REGIONAL_PGC_MARK
                        .load_atomic::<u8>(object.to_raw_address(), Ordering::SeqCst)
                        != 0
            }
            RegionPhase::GmpFinal => {
                r.has_flag(flags::GMP_ALLOCATED)
                    || VM::VMObjectModel::LOCAL_MARK_BIT_SPEC
                        .is_marked::<VM>(object, Ordering::SeqCst)
            }
        }
    }

    #[cfg(feature = "object_pinning")]
    fn pin_object(&self, _object: ObjectReference) -> bool {
        false
    }
    #[cfg(feature = "object_pinning")]
    fn unpin_object(&self, _object: ObjectReference) -> bool {
        false
    }
    #[cfg(feature = "object_pinning")]
    fn is_object_pinned(&self, _object: ObjectReference) -> bool {
        false
    }

    fn is_movable(&self) -> bool {
        true
    }

    #[cfg(feature = "sanity")]
    fn is_sane(&self) -> bool {
        true
    }

    fn initialize_object_metadata(&self, object: ObjectReference, _bytes: usize) {
        #[cfg(feature = "vo_bit")]
        crate::util::metadata::vo_bit::set_vo_bit(object);
        let _ = object;
    }

    #[cfg(feature = "vo_bit")]
    fn is_mmtk_object(&self, addr: Address) -> Option<ObjectReference> {
        crate::util::metadata::vo_bit::is_vo_bit_set_for_addr(addr)
    }

    #[cfg(feature = "vo_bit")]
    fn find_object_from_internal_pointer(
        &self,
        ptr: Address,
        max_search_bytes: usize,
    ) -> Option<ObjectReference> {
        let search_bytes = usize::min(MAX_REGION_OBJECT_SIZE, max_search_bytes);
        crate::util::metadata::vo_bit::find_object_from_internal_pointer::<VM>(ptr, search_bytes)
    }

    fn sft_trace_object(
        &self,
        _queue: &mut crate::plan::tracing::OptionObjectQueue,
        _object: ObjectReference,
        _worker: GCWorkerMutRef,
    ) -> ObjectReference {
        panic!("RegionSpace does not support SFT tracing; Regional uses PlanTrace/RegionalPGCTrace")
    }
}

impl<VM: VMBinding> Space<VM> for RegionSpace<VM> {
    fn as_space(&self) -> &dyn Space<VM> {
        self
    }
    fn as_sft(&self) -> &(dyn SFT + Sync + 'static) {
        self
    }
    fn get_page_resource(&self) -> &dyn PageResource<VM> {
        &self.pr
    }
    fn maybe_get_page_resource_mut(&mut self) -> Option<&mut dyn PageResource<VM>> {
        Some(&mut self.pr)
    }
    fn initialize_sft(&self, sft_map: &mut dyn crate::policy::sft_map::SFTMap) {
        self.common().initialize_sft(self.as_sft(), sft_map)
    }
    fn common(&self) -> &CommonSpace<VM> {
        &self.common
    }
    fn release_multiple_pages(&mut self, _start: Address) {
        unreachable!("RegionSpace releases whole regions")
    }
    fn enumerate_objects(&self, enumerator: &mut dyn ObjectEnumerator) {
        object_enum::enumerate_blocks_from_chunk_map::<Region>(enumerator, &self.chunk_map);
    }
    fn clear_side_log_bits(&self) {}
    fn set_side_log_bits(&self) {}

    /// Carves TLABs from the shared nursery region.
    fn acquire(&self, tls: VMThread, pages: usize, alloc_options: AllocationOptions) -> Address {
        assert!(
            VM::VMActivePlan::is_mutator(tls),
            "GC threads must use RegionSpace::acquire_survivor_region"
        );
        let bytes = pages << LOG_BYTES_IN_PAGE;
        debug_assert!(bytes <= Region::BYTES);
        {
            let mut cur = self.nursery.lock().unwrap();
            if !cur.0.is_zero() && cur.0 + bytes <= cur.1 {
                let start = cur.0;
                cur.0 += bytes;
                return start;
            }
        }

        let Some(region) = self.acquire_region(tls, alloc_options) else {
            return Address::ZERO;
        };
        region.set_state(RegionState::Nursery);
        region.set_age(0);
        region.set_projected_live_bytes(PROJECTED_UNINIT);
        REGIONAL_REGION_FLAGS.store_atomic::<u8>(region.start(), 0, Ordering::SeqCst);
        if self.gmp_active.load(Ordering::SeqCst) {
            region.set_flag(flags::GMP_ALLOCATED);
        }
        self.nursery_regions_since_taxation
            .fetch_add(1, Ordering::SeqCst);
        let mut cur = self.nursery.lock().unwrap();
        // Another thread installed a region. Its tail is wasted.
        *cur = (region.start() + bytes, region.end());
        region.start()
    }
}

impl<VM: VMBinding> crate::policy::gc_work::PolicyTraceObject<VM> for RegionSpace<VM> {
    fn trace_object<Q: ObjectQueue, const KIND: TraceKind>(
        &self,
        queue: &mut Q,
        object: ObjectReference,
        _copy: Option<CopySemantics>,
        worker: &mut GCWorker<VM>,
    ) -> ObjectReference {
        if KIND == TRACE_KIND_GMP {
            self.trace_gmp(queue, object)
        } else {
            self.trace_copy_forward(queue, object, worker)
        }
    }

    fn may_move_objects<const KIND: TraceKind>() -> bool {
        KIND != TRACE_KIND_GMP
    }
}

impl<VM: VMBinding> RegionSpace<VM> {
    pub fn new(args: crate::policy::space::PlanCreateSpaceArgs<VM>, max_age: u8) -> Self {
        assert!(
            VM::VMObjectModel::LOCAL_MARK_BIT_SPEC.is_on_side(),
            "Regional clears GMP mark bits per region and needs them on the side"
        );
        let vm_map = args.vm_map;
        let scheduler = args.scheduler.clone();
        let local_specs = metadata::extract_side_metadata(&[
            MetadataSpec::OnSide(REGIONAL_REGION_STATE),
            MetadataSpec::OnSide(REGIONAL_REGION_AGE),
            MetadataSpec::OnSide(REGIONAL_REGION_FLAGS),
            MetadataSpec::OnSide(REGIONAL_REGION_LIVE),
            MetadataSpec::OnSide(REGIONAL_REGION_PROJECTED),
            MetadataSpec::OnSide(REGIONAL_PGC_MARK),
            *VM::VMObjectModel::LOCAL_MARK_BIT_SPEC,
            *VM::VMObjectModel::LOCAL_FORWARDING_BITS_SPEC,
            *VM::VMObjectModel::LOCAL_FORWARDING_POINTER_SPEC,
        ]);
        let common = CommonSpace::new(args.into_policy_args(true, false, local_specs));
        let space_index = common.descriptor.get_index();
        let log_pages = LOG_BYTES_IN_REGION - LOG_BYTES_IN_PAGE as usize;
        let pr = if common.vmrequest.is_discontiguous() {
            BlockPageResource::new_discontiguous(log_pages, vm_map, scheduler.num_workers())
        } else {
            BlockPageResource::new_contiguous(
                log_pages,
                common.start,
                common.extent,
                vm_map,
                scheduler.num_workers(),
            )
        };
        RegionSpace {
            pr,
            common,
            chunk_map: ChunkMap::new(space_index),
            scheduler,
            nursery: Mutex::new((Address::ZERO, Address::ZERO)),
            nursery_regions_since_taxation: AtomicUsize::new(0),
            survivor_regions_this_gc: AtomicUsize::new(0),
            phase: Atomic::new(RegionPhase::Mutator),
            pgc_abort: AtomicBool::new(false),
            copy_budget_regions: AtomicIsize::new(0),
            gmp_active: AtomicBool::new(false),
            max_age,
            count_live_bytes: AtomicBool::new(false),
            rscl: rscl::RememberedSets::default(),
            abort_count: AtomicUsize::new(0),
            survived_by_age: (0..=max_age).map(|_| AtomicUsize::new(0)).collect(),
            copied_bytes: AtomicUsize::new(0),
            discarded_bytes: AtomicUsize::new(0),
            in_place_bytes: AtomicUsize::new(0),
            destinations: destinations::Destinations::new(max_age),
        }
    }

    fn acquire_region(&self, tls: VMThread, alloc_options: AllocationOptions) -> Option<Region> {
        let pr = self.get_page_resource();
        let pages_reserved = pr.reserve_pages(Region::PAGES);
        let is_mutator = VM::VMActivePlan::is_mutator(tls);
        let gc_triggered = is_mutator && self.get_gc_trigger().poll(false, Some(self.as_space()));
        if gc_triggered && !alloc_options.allow_overcommit {
            self.not_acquiring(tls, alloc_options, pr, pages_reserved, false);
            return None;
        }
        match self.get_new_pages_and_initialize(tls, Region::PAGES, pr, pages_reserved) {
            Some(start) => {
                let region = Region::from_aligned_address(start);
                self.chunk_map.set_allocated(
                    Chunk::from_aligned_address(start.align_down(Chunk::BYTES)),
                    true,
                );
                Some(region)
            }
            None => {
                if is_mutator {
                    self.not_acquiring(tls, alloc_options, pr, pages_reserved, true);
                } else {
                    pr.clear_request(pages_reserved);
                }
                None
            }
        }
    }

    /// Takes a survivor region for age `age`. `None` if the copy budget is spent.
    pub fn acquire_survivor_region(&self, tls: VMThread, age: u8) -> Option<Region> {
        if self.copy_budget_regions.fetch_sub(1, Ordering::SeqCst) <= 0 {
            return None;
        }
        let region = self.acquire_region(tls, AllocationOptions::default())?;
        region.set_state(RegionState::Survivor);
        region.set_age(age);
        // Copies carry their GMP mark, so no `GMP_ALLOCATED`.
        REGIONAL_REGION_FLAGS.store_atomic::<u8>(region.start(), 0, Ordering::SeqCst);
        region.set_live_bytes(0);
        region.set_projected_live_bytes(0);
        self.survivor_regions_this_gc.fetch_add(1, Ordering::SeqCst);
        Some(region)
    }

    /// Takes `min` to `preferred` bytes from the destination of `age`. `None` if the copy budget is
    /// spent.
    pub fn alloc_survivor_chunk(
        &self,
        tls: VMThread,
        age: u8,
        min: usize,
        preferred: usize,
    ) -> Option<(Address, Address)> {
        let carved = self.destinations.carve(age, min, preferred, || {
            self.acquire_survivor_region(tls, age)
        })?;
        self.discarded_bytes
            .fetch_add(carved.discarded, Ordering::Relaxed);
        let bytes = carved.end - carved.start;
        let region = Region::from_unaligned_address(carved.start);
        region.add_projected_live_bytes(bytes);

        if !self.count_live_bytes.load(Ordering::Relaxed) {
            region.add_live_bytes(bytes);
        }

        Some((carved.start, carved.end))
    }

    /// Returns an unused buffer tail. `false` if it is lost.
    pub fn return_survivor_tail(&self, age: u8, cursor: Address, limit: Address) -> bool {
        if !self.destinations.give_back(age, cursor, limit) {
            return false;
        }
        let region = Region::from_unaligned_address(cursor);
        let bytes = limit - cursor;
        if !self.count_live_bytes.load(Ordering::Relaxed) {
            region.set_live_bytes(region.live_bytes().saturating_sub(bytes));
        }
        region.set_projected_live_bytes(region.projected_live_bytes().saturating_sub(bytes));
        true
    }

    /// See [`destinations::Destinations::prepare_collection`].
    pub fn prepare_destinations(&self) {
        let mut claimed = self.destinations.prepare_collection();
        self.rscl.add_claimed(&mut claimed);
    }

    /// Unlogs every object, for InitialMark with SATB.
    pub fn set_log_bits(&self) {
        let spec = VM::VMObjectModel::GLOBAL_LOG_BIT_SPEC.extract_side_spec();
        for r in self.regions() {
            spec.bset_metadata(r.start(), Region::BYTES);
        }
    }

    fn clear_log_bits(&self, start: Address, bytes: usize) {
        // Only SATB has a log bit.
        if self.common.needs_log_bit {
            if let MetadataSpec::OnSide(s) = *VM::VMObjectModel::GLOBAL_LOG_BIT_SPEC.as_spec() {
                s.bzero_metadata(start, bytes);
            }
        }
    }

    /// Clears the metadata of a hole before copying into it.
    fn clear_hole(&self, (start, end): destinations::Hole) {
        let bytes = end - start;
        if let MetadataSpec::OnSide(s) = *VM::VMObjectModel::LOCAL_FORWARDING_BITS_SPEC {
            // Left by an aborted copy of a dead object.
            s.bzero_metadata(start, bytes);
        }
        if let MetadataSpec::OnSide(s) = *VM::VMObjectModel::LOCAL_MARK_BIT_SPEC {
            s.bzero_metadata(start, bytes);
        }
        cards::clear_range(start, bytes);
        self.clear_log_bits(start, bytes);
    }

    /// Frees a region and clears its metadata and cards.
    pub fn release_region(&self, region: Region) {
        // This metadata is word-sized, so it is reset below.
        for spec in [
            REGIONAL_REGION_STATE,
            REGIONAL_REGION_AGE,
            REGIONAL_REGION_FLAGS,
        ] {
            spec.store_atomic::<u8>(region.start(), 0, Ordering::SeqCst);
        }
        REGIONAL_REGION_LIVE.store_atomic::<usize>(region.start(), 0, Ordering::SeqCst);
        REGIONAL_REGION_PROJECTED.store_atomic::<usize>(region.start(), 0, Ordering::SeqCst);
        REGIONAL_PGC_MARK.bzero_metadata(region.start(), Region::BYTES);
        if let MetadataSpec::OnSide(s) = *VM::VMObjectModel::LOCAL_MARK_BIT_SPEC {
            s.bzero_metadata(region.start(), Region::BYTES);
        }
        if let MetadataSpec::OnSide(s) = *VM::VMObjectModel::LOCAL_FORWARDING_BITS_SPEC {
            s.bzero_metadata(region.start(), Region::BYTES);
        }
        #[cfg(feature = "vo_bit")]
        crate::util::metadata::vo_bit::bzero_vo_bit(region.start(), Region::BYTES);
        cards::clear_range(region.start(), Region::BYTES);
        self.clear_log_bits(region.start(), Region::BYTES);
        self.rscl.drop_region(region);
        self.destinations.drop_region(region);
        self.pr.release_block(region);
    }

    /// Non-free regions. Only for single-threaded pause code.
    pub fn regions(&self) -> Vec<Region> {
        let mut v = vec![];
        for chunk in self.chunk_map.all_chunks() {
            for r in chunk.iter_region::<Region>() {
                if r.state() != RegionState::Free {
                    v.push(r);
                }
            }
        }
        v
    }

    /// Pages per region including side metadata. Use for page budgets, since metadata adds several
    /// percent in small heaps.
    pub fn region_cost_pages(&self) -> usize {
        const N: usize = 64;
        let data = N * Region::PAGES;
        (data + self.estimate_side_meta_pages(data)).div_ceil(N)
    }

    pub fn regions_in_use(&self) -> usize {
        self.reserved_pages() / Region::PAGES
    }

    /// Drops the shared nursery region.
    pub fn reset_nursery(&self) {
        *self.nursery.lock().unwrap() = (Address::ZERO, Address::ZERO);
    }

    pub fn flush_page_resource(&self) {
        self.pr.flush_all();
    }

    /// Copies a collected object and returns its new address. After an abort, marks it in place.
    pub fn trace_copy_forward<Q: ObjectQueue>(
        &self,
        queue: &mut Q,
        object: ObjectReference,
        worker: &mut GCWorker<VM>,
    ) -> ObjectReference {
        let region = Region::containing(object);
        if !region.has_flag(flags::IN_CS) {
            return object; // not collected: live by definition
        }
        if REGIONAL_PGC_MARK.load_atomic::<u8>(object.to_raw_address(), Ordering::SeqCst) != 0 {
            return object; // already marked in place
        }
        if region.has_flag(flags::NO_EVACUATE) {
            // No one forwards here, so the mark decides ownership.
            let was = REGIONAL_PGC_MARK.fetch_or_atomic::<u8>(
                object.to_raw_address(),
                1,
                Ordering::SeqCst,
            );
            if was == 0 {
                region.set_flag(flags::MARKED_IN_PLACE);
                self.count_in_place(region, object);
                queue.enqueue(object);
            }
            return object;
        }
        let status = object_forwarding::attempt_to_forward::<VM>(object);
        if object_forwarding::state_is_forwarded_or_being_forwarded(status) {
            return object_forwarding::spin_and_get_forwarded_object::<VM>(object, status);
        }
        // We own `object` (BEING_FORWARDED).
        if !self.pgc_abort.load(Ordering::Relaxed) {
            // The copy may be larger than `get_current_size`.
            let bytes = VM::VMObjectModel::get_size_when_copied(object);
            let ctx = unsafe { worker.get_copy_context_mut().region[0].assume_init_mut() };
            if ctx.reserve(region.age(), bytes) {
                let new_object = object_forwarding::forward_object::<VM>(
                    object,
                    CopySemantics::Mature,
                    worker.get_copy_context_mut(),
                    |new| {
                        // `on_object_forwarded` would set the mark bit, which belongs to the GMP.
                        // The marker skips marked copies.
                        #[cfg(feature = "vo_bit")]
                        crate::util::metadata::vo_bit::set_vo_bit(new);
                        if cards::is_remembered(object.to_raw_address()) {
                            cards::remember_object(new);
                        }
                    },
                );
                if self.count_live_bytes.load(Ordering::Relaxed) {
                    Region::containing(new_object)
                        .add_live_bytes(VM::VMObjectModel::get_current_size(new_object));
                }
                if self.gmp_active.load(Ordering::Relaxed) {
                    Self::migrate_gmp_state(region, object, new_object);
                }
                queue.enqueue(new_object);
                return new_object;
            }
            if !self.pgc_abort.swap(true, Ordering::SeqCst) {
                self.abort_count.fetch_add(1, Ordering::SeqCst);
                info!("Regional: copy-forward abort (out of survivor space); marking in place");
            }
        }
        // Set the mark, then release the forwarding claim.
        let was =
            REGIONAL_PGC_MARK.fetch_or_atomic::<u8>(object.to_raw_address(), 1, Ordering::SeqCst);
        region.set_flag(flags::MARKED_IN_PLACE);
        object_forwarding::clear_forwarding_bits::<VM>(object);
        if was == 0 {
            self.count_in_place(region, object);
            queue.enqueue(object);
        }
        object
    }

    /// Counts an object of `region` marked in place.
    fn count_in_place(&self, region: Region, object: ObjectReference) {
        let bytes = VM::VMObjectModel::get_current_size(object);
        region.add_live_bytes(bytes);
        self.in_place_bytes.fetch_add(bytes, Ordering::Relaxed);
        self.survived_by_age[region.age() as usize].fetch_add(bytes, Ordering::Relaxed);
    }

    /// Moves GMP mark and card state to a copy. Copies from `GMP_ALLOCATED` regions are marked for
    /// FinalMark to scan.
    fn migrate_gmp_state(region: Region, object: ObjectReference, new_object: ObjectReference) {
        let mark = VM::VMObjectModel::LOCAL_MARK_BIT_SPEC;
        let implicit = region.has_flag(flags::GMP_ALLOCATED);
        if implicit || mark.is_marked::<VM>(object, Ordering::Relaxed) {
            mark.mark::<VM>(new_object, Ordering::Relaxed);
            let card = cards::card_start(object.to_raw_address());
            if implicit || cards::load(card) & cards::GMP_DIRTY != 0 {
                cards::set_bits(
                    cards::card_start(new_object.to_raw_address()),
                    cards::GMP_DIRTY,
                );
            }
        }
    }

    // GMP

    /// Marks `object` for the GMP. `GMP_ALLOCATED` objects are already live.
    pub fn trace_gmp<Q: ObjectQueue>(
        &self,
        queue: &mut Q,
        object: ObjectReference,
    ) -> ObjectReference {
        let region = Region::containing(object);
        if region.has_flag(flags::GMP_ALLOCATED) {
            return object;
        }
        let spec = VM::VMObjectModel::LOCAL_MARK_BIT_SPEC;
        // The CAS also fails if a neighbor bit changes, so retry.
        while !spec.is_marked::<VM>(object, Ordering::Relaxed) {
            if spec
                .compare_exchange_metadata::<VM, u8>(
                    object,
                    0,
                    1,
                    None,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                )
                .is_ok()
            {
                queue.enqueue(object);
                break;
            }
        }
        object
    }

    /// Clears GMP marks and starts rebuilding overflowed RSCLs. Live bytes stay until the GMP ends.
    pub fn prepare_gmp(&self) {
        for r in self.regions() {
            if let MetadataSpec::OnSide(s) = *VM::VMObjectModel::LOCAL_MARK_BIT_SPEC {
                s.bzero_metadata(r.start(), Region::BYTES);
            }
            r.clear_flag(flags::GMP_ALLOCATED);
            cards::clear_bits_in_range(r.start(), r.end(), cards::GMP_DIRTY);
        }
        self.rscl.prepare_rebuild();
        self.gmp_active.store(true, Ordering::SeqCst);
    }

    /// Drops the running mark before a global GC.
    pub fn abort_gmp(&self) {
        for r in self.regions() {
            r.clear_flag(flags::GMP_ALLOCATED);
        }
        self.gmp_active.store(false, Ordering::SeqCst);
    }

    /// FinalMark sweep of one region. Frees it if dead, else measures its live bytes and finds
    /// holes. Different regions may be swept in parallel. Returns whether it freed the region.
    pub fn sweep_gmp_region(&self, r: Region) -> bool {
        if r.has_flag(flags::GMP_ALLOCATED) {
            r.clear_flag(flags::GMP_ALLOCATED | flags::LIVE_KNOWN);
            r.set_live_bytes(Region::BYTES); // unknown, so treat as full
            return false;
        }
        let mark = VM::VMObjectModel::LOCAL_MARK_BIT_SPEC;
        let mut finder = destinations::HoleFinder::new(r.start(), r.end());
        let mut live = 0;
        let mut count = |o: ObjectReference| {
            let bytes = VM::VMObjectModel::get_current_size(o);
            live += bytes;
            finder.live(o.to_object_start::<VM>(), bytes);
        };
        if cfg!(feature = "regional_cards") {
            // VO bits cover every object.
            self.scrub_region(r, |o| {
                let live = mark.is_marked::<VM>(o, Ordering::SeqCst);
                if live {
                    count(o);
                }
                live
            });
        } else {
            Self::for_each_gmp_marked(r, count);
            self.scrub_region(r, |o| mark.is_marked::<VM>(o, Ordering::SeqCst));
        }
        if live == 0 {
            self.release_region(r);
            return true;
        }
        r.set_live_bytes(live);
        // Restart the estimate from the measurement.
        r.set_projected_live_bytes(live);
        r.set_flag(flags::LIVE_KNOWN);
        cards::clear_bits_in_range(r.start(), r.end(), cards::GMP_DIRTY);
        // The next PGC collects nursery regions anyway.
        if r.state() == RegionState::Old {
            let holes = finder.finish();
            for &h in holes.iter() {
                self.clear_hole(h);
            }
            self.destinations.set_holes(r, holes);
        }
        false
    }

    /// Ends the global mark. Call after sweeping every region.
    pub fn finish_gmp(&self) {
        self.rscl.complete_rebuild();
        self.gmp_active.store(false, Ordering::SeqCst);
        self.flush_page_resource();
    }

    /// Clears the object bits of dead objects, so card scans skip them, and their VO bits.
    /// `is_live` sees every object with an object bit, in address order, then with `vo_bit` but
    /// not `regional_cards` every object with a VO bit.
    pub fn scrub_region(&self, r: Region, mut is_live: impl FnMut(ObjectReference) -> bool) {
        let mut dead = vec![];
        cards::for_each_object_in_range(r.start(), r.end(), |o| {
            if !is_live(o) {
                dead.push(o);
            }
        });
        for o in dead {
            cards::clear_object_bit(o);
        }

        #[cfg(all(feature = "vo_bit", not(feature = "regional_cards")))]
        {
            let mut dead = vec![];
            crate::util::metadata::side_metadata::spec_defs::VO_BIT.scan_non_zero_values::<u8>(
                r.start(),
                r.end(),
                &mut |a| {
                    let o = crate::util::metadata::vo_bit::get_object_ref_for_vo_addr(a);
                    if !is_live(o) {
                        dead.push(o);
                    }
                },
            );
            for o in dead {
                crate::util::metadata::vo_bit::unset_vo_bit(o);
            }
        }
    }

    /// Visits objects of `r` with a GMP mark, in address order. Needs a side mark bit.
    pub fn for_each_gmp_marked(r: Region, mut f: impl FnMut(ObjectReference)) {
        let MetadataSpec::OnSide(s) = *VM::VMObjectModel::LOCAL_MARK_BIT_SPEC.as_spec() else {
            unreachable!("Regional needs a side mark bit without `regional_cards`")
        };
        s.scan_non_zero_values::<u8>(r.start(), r.end(), &mut |a| {
            // Mark bits are set at object reference addresses.
            f(unsafe { ObjectReference::from_raw_address_unchecked(a) })
        });
    }
}
