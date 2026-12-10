use atomic::Ordering;

use crate::plan::tracing::{ObjectQueue, OptionObjectQueue};
use crate::policy::sft::GCWorkerMutRef;
use crate::policy::sft::SFT;
use crate::policy::space::{CommonSpace, Space};
use crate::util::alloc::allocator::AllocationOptions;
use crate::util::constants::BYTES_IN_PAGE;
use crate::util::heap::{FreeListPageResource, PageResource};
use crate::util::metadata;
use crate::util::metadata::side_metadata::spec_defs::LOS_PAGE_REUSE_COUNT;
use crate::util::metadata::MetadataSpec;
use crate::util::object_enum::ClosureObjectEnumerator;
use crate::util::object_enum::ObjectEnumerator;
use crate::util::opaque_pointer::*;
use crate::util::rc::RefCountHelper;
use crate::util::treadmill::TreadMill;
use crate::util::{Address, ObjectReference};
use crate::vm::ObjectModel;
use crate::vm::VMBinding;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;

#[allow(unused)]
const PAGE_MASK: usize = !(BYTES_IN_PAGE - 1);

const MARK_BIT: u8 = 0b01;
const NURSERY_BIT: u8 = 0b10;
#[allow(unused)]
const LOS_BIT_MASK: u8 = 0b11;

/// The states of the [`ObjectModel::LOCAL_LOS_MARK_NURSERY_SPEC`] metadata in tracing-based GC.
///
/// # The states
///
/// LOS objects can be in one of the three states at any time:
///
/// | State               | `NURSERY_BIT` | `MARK_BIT`         |
/// |---------------------|---------------|--------------------|
/// | Nursery             | 1             | disregarded        |
/// | MatureUnmarked      | 0             | `!= mark_state`    |
/// | MatureMarked        | 0             | `== mark_state`    |
///
/// Note that there is no "nursery marked" state.  Nursery objects are promoted when marked.
///
/// When encoded as the two-bit metadata, both `0b10` and `0b11` represents the Nursery state.  When
/// the [`NURSERY_BIT`] is 0, it is mature, and the [`MARK_BIT`] represents "marked" if it is equal
/// to [`LargeObjectSpace::mark_state`].
///
/// When flipping the meaning of the mark bit, MatureUnmarked becomes MatureMarked, and MatureMarked
/// becomes MatureUnmarked. However, the Nursery state remains the Nursery state because the mark
/// bit is ignored.
///
/// # In tracing collectors
///
/// In tracing collectors, allowed state transitions are:
///
/// ```text
///  allocate (normal)          allocate (as live)
///  │                          |
///  │   ┌──┐flip mark state    |
///  │   │  │                   |
/// ┌▼───▼──┴─┐         ┌───────▼──────┐ flip mark state ┌────────────────┐
/// │         │ mark    │              ├────────────────►│                │
/// │ Nursery │────────►│ MatureMarked │                 │ MatureUnmarked │
/// │         │         │              │◄────────────────┤                │
/// └─────────┘         └──────────────┘ mark            └────────────────┘
/// ```
///
/// Newly allocated objects can be either in the `Nursery` state (for normal allocations) or the
/// `MatureMarked` state (when allocating as live for concurrent GC).  Note that right before
/// flipping mark state (at the beginning of a full-heap GC), all objects must be either in the
/// `Nursery` state or the `MatureMarked` state.  There must not be unmarked mature objects,
/// otherwise it is an error.  After flipping, all objects become unmarked (Nursery remains Nursery,
/// and MatureMarked becomes MatureUnmarked).
///
/// # In RC collectors
///
/// In RC collectors (currently just LXR), the `NURSERY_BIT` is unused, and the `Nursery` state is
/// unused.
///
/// ```text
///         allocate
///         |
/// ┌───────▼──────┐ flip mark state ┌────────────────┐
/// │              ├────────────────►│                │
/// │ MatureMarked │                 │ MatureUnmarked │
/// │              │◄────────────────┤                │
/// └──────────────┘ mark            └────────────────┘
/// ```
///
/// Newly allocated objects are always in the `MatureMarked` state.  There are two reasons:
///
/// 1.  When backup tracing is *not* in progress, all (surviving) objects are in the `MatureMarked`
///     state.  Allocating new objects in the `MatureMarked` state just makes them look like any
///     other objects.  During RC collections, only the reference counts are used, and the
///     `MatureMarked` state is disregared.
/// 2.  When backup tracing starts (the InitialMark pause or the Full pause), the meaning of the
///     mark bit is flipped, and all `MatureMarked` objects become `MatureUnmarked`.  Objects
///     allocated during concurrent marking are in the `MatureMarked` state, too.  They will be
///     conservatively considered as "marked", just like SATB-based concurrent tracing collectors.
///     At the end of tracing, objects that are in the `MatureUnmarked` state have been dead since
///     tracing started, i.e. they have been dead in the snapshot in the beginning (SATB).
mod mark_nursery_bits_states {
    use super::NURSERY_BIT;

    /// Return true if the mark-nursery state represents the `Nursery` state.
    pub fn is_nursery(state: u8) -> bool {
        state & NURSERY_BIT == NURSERY_BIT
    }

    /// Return true if the mark-nursery state represents a marked state (i.e. the `MatureMarked`
    /// state). All other states are considered unmarked.
    pub fn is_marked(state: u8, mark_state: u8) -> bool {
        state == mark_state
    }
}

/// This type implements a policy for large objects. Each instance corresponds
/// to one Treadmill space.
pub struct LargeObjectSpace<VM: VMBinding> {
    common: CommonSpace<VM>,
    pr: FreeListPageResource<VM>,
    mark_state: u8,
    in_nursery_gc: bool,
    /// While set, every object is live (a young-generation collection).
    all_live: std::sync::atomic::AtomicBool,
    treadmill: TreadMill,
    clear_log_bit_on_sweep: bool,
    pub num_pages_released_lazy: AtomicUsize,
    pub rc_enabled: bool,
    pub(crate) rc: RefCountHelper<VM>,
    pub is_end_of_satb_or_full_gc: bool,
    /// Whether newly allocated LOS objects should bump `LOS_PAGE_REUSE_COUNT` on their pages, so
    /// remembered-set entries recorded against a page's previous occupant are invalidated. Only
    /// needed while concurrent marking can be validating a remembered set; set/cleared by the
    /// owning plan (currently only LXR) as concurrent marking starts/ends.
    pub(crate) bump_page_reuse_count: AtomicBool,
}

impl<VM: VMBinding> SFT for LargeObjectSpace<VM> {
    fn name(&self) -> &'static str {
        self.get_name()
    }
    fn is_live(&self, object: ObjectReference) -> bool {
        if self.all_live.load(Ordering::Relaxed) {
            return true;
        }
        if self.rc_enabled {
            if self.is_end_of_satb_or_full_gc {
                return self.is_marked(object) && self.rc.count(object) > 0;
            }
            return self.rc.count(object) > 0;
        }
        self.is_marked(object)
    }
    fn is_reachable(&self, object: ObjectReference) -> bool {
        if self.rc_enabled {
            self.test_mark_bit(object, self.mark_state) && self.rc.count(object) > 0
        } else {
            self.is_live(object)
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
        true
    }
    fn is_movable(&self) -> bool {
        false
    }
    #[cfg(feature = "sanity")]
    fn is_sane(&self) -> bool {
        true
    }

    fn initialize_object_metadata(&self, object: ObjectReference, bytes: usize) {
        // VO bit: Set for all objects.
        #[cfg(feature = "vo_bit")]
        crate::util::metadata::vo_bit::set_vo_bit(object);
        #[cfg(all(feature = "vo_bit", debug_assertions))]
        {
            use crate::util::constants::LOG_BYTES_IN_PAGE;
            let vo_addr = object.to_raw_address();
            let offset_from_page_start = vo_addr & ((1 << LOG_BYTES_IN_PAGE) - 1) as usize;
            debug_assert!(
                offset_from_page_start < crate::util::metadata::vo_bit::VO_BIT_WORD_TO_REGION,
                "The raw address of ObjectReference is not in the first 512 bytes of a page. The internal pointer searching for LOS won't work."
            );
        }

        if self.rc_enabled {
            // Add to treadmill nursery
            self.treadmill.add_to_treadmill(object, true);
            // Initialize the object to the MatureMarked state.
            VM::VMObjectModel::LOCAL_LOS_MARK_NURSERY_SPEC.store_atomic::<VM, u8>(
                object,
                self.mark_state,
                None,
                Ordering::SeqCst,
            );
            // Initialize metadata
            if self.bump_page_reuse_count.load(Ordering::Acquire) {
                for off in (0..bytes).step_by(BYTES_IN_PAGE) {
                    let a = object.to_raw_address() + off;
                    let count = LOS_PAGE_REUSE_COUNT.load_atomic::<u8>(a, Ordering::SeqCst);
                    let new_count = if count == u8::MAX { 0 } else { count + 1 };
                    LOS_PAGE_REUSE_COUNT.store_atomic::<u8>(a, new_count, Ordering::SeqCst);
                }
            }
            return;
        }

        let allocate_as_live = self.should_allocate_as_live();
        let into_nursery = !allocate_as_live;

        {
            let mark_nursery_state = if into_nursery {
                // If we allocate the object into nursery,
                // the initial state will be Nursery.
                // It is considered the Nursery state as long as the NURSERY_BIT is set,
                // regardless of the mark state.
                NURSERY_BIT
            } else {
                // If we allocate an object as live,
                // the initial state will be MatureMarked.
                // The NURSERY_BIT bit is not set,
                // and the mark bit is equal to `self.mark_state`.
                self.mark_state
            };

            VM::VMObjectModel::LOCAL_LOS_MARK_NURSERY_SPEC.store_atomic::<VM, u8>(
                object,
                mark_nursery_state,
                None,
                Ordering::SeqCst,
            );
        }

        // global unlog bit: Set if `unlog_allocated_object`.  Ensure it is not set otherwise.
        if self.common.unlog_allocated_object {
            debug_assert!(self.common.needs_log_bit);
            debug_assert!(
                !allocate_as_live,
                "Currently only ConcurrentImmix can allocate as live, and it doesn't unlog allocated objects in LOS."
            );

            VM::VMObjectModel::GLOBAL_LOG_BIT_SPEC.mark_as_unlogged::<VM>(object, Ordering::SeqCst);
        } else {
            #[cfg(debug_assertions)]
            if self.common.needs_log_bit {
                debug_assert_eq!(
                    VM::VMObjectModel::GLOBAL_LOG_BIT_SPEC.load_atomic::<VM, u8>(
                        object,
                        None,
                        Ordering::Acquire
                    ),
                    0
                );
            }
        }

        // Add to the treadmill.  Nursery and mature objects need to be added to different sets.
        self.treadmill.add_to_treadmill(object, into_nursery);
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
        use crate::{util::metadata::vo_bit, MMAPPER};

        let mmap_granularity = MMAPPER.granularity();

        // We need to check if metadata address is mapped or not.  But we make use of the granularity of
        // the `Mmapper` to reduce the number of checks.  This records the start of a grain that is
        // tested to be mapped.
        let mut mapped_grain = Address::MAX;

        // For large object space, it is a bit special. We only need to check VO bit for each page.
        let mut cur_page = ptr.align_down(BYTES_IN_PAGE);
        let low_page = ptr
            .saturating_sub(max_search_bytes)
            .align_down(BYTES_IN_PAGE);
        while cur_page >= low_page {
            if cur_page < mapped_grain {
                if !cur_page.is_mapped() {
                    // If the page start is not mapped, there can't be an object in it.
                    return None;
                }
                // This is mapped. No need to check for this chunk.
                mapped_grain = cur_page.align_down(mmap_granularity);
            }
            // For performance, we only check the first word which maps to the first 512 bytes in the page.
            // In almost all the cases, it should be sufficient.
            // However, if the raw address of ObjectReference is not in the first 512 bytes, this won't work.
            // We assert this when we set VO bit for LOS.
            if vo_bit::get_raw_vo_bit_word(cur_page) != 0 {
                // Find the exact address that has vo bit set
                for offset in 0..vo_bit::VO_BIT_WORD_TO_REGION {
                    let addr = cur_page + offset;
                    if unsafe { vo_bit::is_vo_addr(addr) } {
                        return vo_bit::is_internal_ptr_from_vo_bit::<VM>(addr, ptr);
                    }
                }
                unreachable!(
                    "We found vo bit in the raw word, but we cannot find the exact address"
                );
            }

            cur_page -= BYTES_IN_PAGE;
        }
        None
    }
    fn sft_trace_object(
        &self,
        queue: &mut OptionObjectQueue,
        object: ObjectReference,
        _worker: GCWorkerMutRef,
    ) -> ObjectReference {
        self.trace_object(queue, object)
    }

    fn debug_print_object_info(&self, object: ObjectReference) {
        let mark_nursery_state = VM::VMObjectModel::LOCAL_LOS_MARK_NURSERY_SPEC
            .load_atomic::<VM, u8>(object, None, Ordering::SeqCst);
        let mark_state = self.mark_state;
        println!("mark_nursery_state = 0b{:02b}", mark_nursery_state);
        println!("LOS mark state = {}", mark_state);
        println!("marked = {}", self.is_marked(object));
        if self.rc_enabled {
            let rc = self.rc.count(object);
            println!("RC = {}", rc);
        } else {
            let is_in_nursery = mark_nursery_bits_states::is_nursery(mark_nursery_state);
            println!("is in nursery = {}", is_in_nursery);
        }
        self.common.debug_print_object_global_info(object);
    }
}

impl<VM: VMBinding> Space<VM> for LargeObjectSpace<VM> {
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

    fn release_multiple_pages(&mut self, start: Address) {
        self.pr.release_pages(start);
    }

    fn enumerate_objects(&self, enumerator: &mut dyn ObjectEnumerator) {
        // `MMTK::enumerate_objects` is not allowed during GC, so the collection nursery and the
        // from space must be empty.  In `ConcurrentImmix`, mutators may run during GC and call
        // `MMTK::enumerate_objects`.  It has undefined behavior according to the current API, so
        // the assertion failure is expected.
        assert!(
            self.treadmill.is_collect_nursery_empty(),
            "Collection nursery is not empty"
        );
        assert!(
            self.treadmill.is_from_space_empty(),
            "From-space is not empty"
        );

        // Visit objects in the allocation nursery and the to-space, which contain young and old
        // objects, respectively, during mutator time.
        self.treadmill.enumerate_objects(enumerator, false);
    }

    fn clear_side_log_bits(&self) {
        let mut enumerator = ClosureObjectEnumerator::<_, VM>::new(|object| {
            VM::VMObjectModel::GLOBAL_LOG_BIT_SPEC.clear::<VM>(object, Ordering::SeqCst);
        });
        // Visit all objects.  It can be ordered arbitrarily with `Self::Release` which sweeps dead
        // objects (removing them from the treadmill) and clears their unlog bits, too.
        self.treadmill.enumerate_objects(&mut enumerator, true);
    }

    fn set_side_log_bits(&self) {
        let mut enumerator = ClosureObjectEnumerator::<_, VM>::new(|object| {
            VM::VMObjectModel::GLOBAL_LOG_BIT_SPEC.mark_as_unlogged::<VM>(object, Ordering::SeqCst);
        });
        // Visit all objects.
        self.treadmill.enumerate_objects(&mut enumerator, true);
    }
}

use crate::scheduler::GCWorker;
use crate::util::copy::CopySemantics;

impl<VM: VMBinding> crate::policy::gc_work::PolicyTraceObject<VM> for LargeObjectSpace<VM> {
    fn trace_object<Q: ObjectQueue, const KIND: crate::policy::gc_work::TraceKind>(
        &self,
        queue: &mut Q,
        object: ObjectReference,
        _copy: Option<CopySemantics>,
        _worker: &mut GCWorker<VM>,
    ) -> ObjectReference {
        self.trace_object(queue, object)
    }
    fn may_move_objects<const KIND: crate::policy::gc_work::TraceKind>() -> bool {
        false
    }
}

impl<VM: VMBinding> LargeObjectSpace<VM> {
    pub fn new(
        args: crate::policy::space::PlanCreateSpaceArgs<VM>,
        protect_memory_on_release: bool,
        clear_log_bit_on_sweep: bool,
    ) -> Self {
        let is_discontiguous = args.vmrequest.is_discontiguous();
        let vm_map = args.vm_map;
        let rc_enabled = args.constraints.rc_enabled;
        let specs = if rc_enabled {
            vec![
                *VM::VMObjectModel::LOCAL_LOS_MARK_NURSERY_SPEC,
                MetadataSpec::OnSide(LOS_PAGE_REUSE_COUNT),
            ]
        } else {
            vec![*VM::VMObjectModel::LOCAL_LOS_MARK_NURSERY_SPEC]
        };
        let policy_args =
            args.into_policy_args(false, false, metadata::extract_side_metadata(&specs));
        let common = CommonSpace::new(policy_args);
        let mut pr = if is_discontiguous {
            FreeListPageResource::new_discontiguous(vm_map)
        } else {
            FreeListPageResource::new_contiguous(common.start, common.extent, vm_map)
        };
        pr.protect_memory_on_release = if protect_memory_on_release {
            Some(common.mmap_protection())
        } else {
            None
        };
        LargeObjectSpace {
            pr,
            common,
            mark_state: 0,
            in_nursery_gc: false,
            all_live: std::sync::atomic::AtomicBool::new(false),
            treadmill: TreadMill::new(),
            clear_log_bit_on_sweep,
            num_pages_released_lazy: Default::default(),
            rc_enabled: false,
            rc: RefCountHelper::NEW,
            is_end_of_satb_or_full_gc: false,
            bump_page_reuse_count: AtomicBool::new(false),
        }
    }

    fn release_object(&self, object: ObjectReference) -> usize {
        let start = get_super_page(object.to_object_start::<VM>());
        #[cfg(feature = "vo_bit")]
        crate::util::metadata::vo_bit::unset_vo_bit(object);
        if self.rc_enabled {
            debug_assert_eq!(self.rc.count(object), 0);
            let pages = self.pr.get_pages(start);
            // TODO: Currently this code path assumes the collector is LXR and it uses field log bit.
            // When we can use object log bit for LXR, we should merge with `sweep_large_pages`
            // and clear object log bit instead.
            VM::VMObjectModel::GLOBAL_FIELD_UNLOG_BIT_SPEC
                .as_spec()
                .extract_side_spec()
                .bzero_metadata(start, pages * BYTES_IN_PAGE);
        }
        self.pr.release_pages(start)
    }

    pub fn release_rc_nursery_objects(&self) {
        debug_assert!(self.rc_enabled);
        // promote nursery objects or release dead nursery
        for o in self.treadmill.collect_alloc_nursery() {
            if self.rc.count(o) == 0 {
                self.release_object(o);
            } else {
                self.treadmill.add_to_treadmill(o, false);
            }
        }
    }

    /// Address ranges of the young objects this nursery GC has not reached. `release` frees
    /// them.
    pub fn unreached_young_ranges(&self) -> Vec<std::ops::Range<Address>> {
        let mut ranges = vec![];
        self.treadmill.for_each_in_collect_nursery(|o| {
            let start = o.to_object_start::<VM>();
            ranges.push(start..start + VM::VMObjectModel::get_current_size(*o));
        });
        ranges
    }

    /// Report every object as live until reset (for collections that do not trace this space).
    pub fn set_all_live(&self, all_live: bool) {
        self.all_live.store(all_live, Ordering::Relaxed);
    }

    pub fn prepare(&mut self, full_heap: bool) {
        if full_heap {
            self.mark_state = MARK_BIT - self.mark_state;
        }
        self.num_pages_released_lazy.store(0, Ordering::Relaxed);
        if self.rc_enabled {
            return;
        }
        self.treadmill.flip(full_heap);
        self.in_nursery_gc = !full_heap;
    }

    pub fn release(&mut self, full_heap: bool) {
        if self.rc_enabled {
            self.release_rc_nursery_objects();
            return;
        }
        // We swapped the allocation nursery and the collection nursery when GC starts, and we don't
        // add objects to the allocation nursery during GC.  It should have remained empty during
        // the whole GC.
        debug_assert!(self.treadmill.is_alloc_nursery_empty());

        self.sweep_large_pages(true);
        debug_assert!(self.treadmill.is_collect_nursery_empty());
        if full_heap {
            self.sweep_large_pages(false);
            debug_assert!(self.treadmill.is_from_space_empty());
        }
    }

    // Allow nested-if for this function to make it clear that test_and_mark() is only executed
    // for the outer condition is met.
    #[allow(clippy::collapsible_if)]
    pub fn trace_object<Q: ObjectQueue>(
        &self,
        queue: &mut Q,
        object: ObjectReference,
    ) -> ObjectReference {
        #[cfg(feature = "vo_bit")]
        debug_assert!(
            crate::util::metadata::vo_bit::is_vo_bit_set(object),
            "{:x}: VO bit not set",
            object
        );

        if self.rc_enabled {
            if self.test_and_mark(object).is_ok() {
                queue.enqueue(object);
            }
            return object;
        }

        // We don't check if the current GC is a nursery GC,
        // and we don't check if `object` is in nursery.
        // test_and_mark will always transition the state to MatureMarked.
        // If the object is already in the MatureMarked state, test_and_mark will not do anything.
        if let Ok(old_state) = self.test_and_mark(object) {
            let was_nursery_object = mark_nursery_bits_states::is_nursery(old_state);
            trace!(
                "Marked LOS object {}.  It {} a nursery object",
                object,
                if was_nursery_object { "was" } else { "was not" }
            );
            // If the object was a nursery object, we move it to `to_space` in the treadmill.
            self.treadmill.copy(object, was_nursery_object);
            // We just moved the object out of the logical nursery, mark it as unlogged.
            // We also unlog mature objects as their unlog bit may have been unset before the
            // full-heap GC
            if self.common.unlog_traced_object {
                VM::VMObjectModel::GLOBAL_LOG_BIT_SPEC
                    .mark_as_unlogged::<VM>(object, Ordering::SeqCst);
            }
            queue.enqueue(object);
        } else {
            trace!("LOS object {} is already marked", object);
        }

        object
    }

    fn sweep_large_pages(&mut self, sweep_nursery: bool) {
        let sweep = |object: ObjectReference| {
            // Clear log bits for dead objects to prevent a new nursery object having the unlog bit set
            // TODO: This code path assumes the log bit is object log bit instead of field log bit.
            // When generational plans and ConcurrentImmix support field log bit,
            // we can push this clean-up operation into `Self::release_object`.
            if self.clear_log_bit_on_sweep {
                VM::VMObjectModel::GLOBAL_LOG_BIT_SPEC.clear::<VM>(object, Ordering::SeqCst);
            }
            self.release_object(object);
        };
        if sweep_nursery {
            for object in self.treadmill.collect_nursery() {
                sweep(object);
            }
        } else {
            for object in self.treadmill.collect_mature() {
                sweep(object)
            }
        }
    }

    /// Enumerate objects in the to-space.  It is a workaround for OVC which currently needs
    /// to enumerate reachable objects for during reference forwarding.
    pub(crate) fn enumerate_to_space_objects(&self, enumerator: &mut dyn ObjectEnumerator) {
        // This function is intended to enumerate objects in the to-space.
        // The alloc nursery should have remained empty during the GC.
        debug_assert!(self.treadmill.is_alloc_nursery_empty());
        // We only need to visit the to_space, which contains all objects determined to be live.
        self.treadmill.enumerate_objects(enumerator, false);
    }

    /// Allocate an object
    pub fn allocate_pages(
        &self,
        tls: VMThread,
        pages: usize,
        alloc_options: AllocationOptions,
    ) -> Address {
        let start = self.acquire(tls, pages, alloc_options);
        if !start.is_zero() && self.should_allocate_logged() {
            VM::VMObjectModel::GLOBAL_LOG_BIT_SPEC
                .bulk_mark_as_logged(start, crate::util::conversions::pages_to_bytes(pages));
        }
        start
    }

    /// Attempt to mark `object`.  Return `true` if this invocation marked the object.
    pub fn attempt_mark(&self, object: ObjectReference) -> bool {
        self.test_and_mark(object).is_ok()
    }

    pub fn rc_free(&self, o: ObjectReference) {
        if self.treadmill.remove_mature(o) {
            let pages = self.release_object(o);
            self.num_pages_released_lazy
                .fetch_add(pages, Ordering::Relaxed);
        }
    }

    /// Test if the nursery-mark state is in the marked state.  If not, it will atomically change
    /// the state to marked (`MatureMarked`, which implies clearing the nursery bit).  Returns
    /// `Ok(old_state)` if this invocation marked the object, or `Err(old_state)` if the object is
    /// already in the marked state.  In either case, `old_state` is the old state before the atomic
    /// operation.
    fn test_and_mark(&self, object: ObjectReference) -> Result<u8, u8> {
        let mark_state = self.mark_state;
        VM::VMObjectModel::LOCAL_LOS_MARK_NURSERY_SPEC.fetch_update_metadata::<VM, u8, _>(
            object,
            Ordering::SeqCst,
            Ordering::SeqCst,
            |old_value| {
                (!mark_nursery_bits_states::is_marked(old_value, mark_state)).then_some(mark_state)
            },
        )
    }

    /// Test if the mark bit of `LOCAL_LOS_MARK_NURSERY_SPEC` is equal to `value`.
    fn test_mark_bit(&self, object: ObjectReference, value: u8) -> bool {
        VM::VMObjectModel::LOCAL_LOS_MARK_NURSERY_SPEC.load_atomic::<VM, u8>(
            object,
            None,
            Ordering::SeqCst,
        ) & MARK_BIT
            == value
    }

    pub fn sweep_rc_mature_objects_after_satb(&self, is_live: &impl Fn(ObjectReference) -> bool) {
        self.treadmill.retain_mature(|o| {
            if !is_live(*o) {
                self.rc.set(*o, 0);
                let pages = self.release_object(*o);
                self.num_pages_released_lazy
                    .fetch_add(pages, Ordering::Relaxed);
                false
            } else {
                true
            }
        });
    }

    /// Check if a given object is marked
    pub fn is_marked(&self, object: ObjectReference) -> bool {
        let mark_nursery_state = VM::VMObjectModel::LOCAL_LOS_MARK_NURSERY_SPEC
            .load_atomic::<VM, u8>(object, None, Ordering::SeqCst);

        mark_nursery_bits_states::is_marked(mark_nursery_state, self.mark_state)
    }
}

fn get_super_page(cell: Address) -> Address {
    cell.align_down(BYTES_IN_PAGE)
}
