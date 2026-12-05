use super::barrier::RegionalSatbSemantics;
use super::global::Regional;
use crate::plan::barriers::{Barrier, SATBBarrier};
use crate::plan::concurrent::Pause;
use crate::plan::mutator_context::{
    common_prepare_func, common_release_func, create_allocator_mapping, create_space_mapping,
    Mutator, MutatorBuilder, MutatorConfig, ReservedAllocators,
};
use crate::plan::AllocationSemantics;
use crate::util::alloc::allocators::AllocatorSelector;
use crate::util::alloc::BumpAllocator;
use crate::util::{VMMutatorThread, VMWorkerThread};
use crate::vm::VMBinding;
use crate::MMTK;
use enum_map::EnumMap;

const RESERVED_ALLOCATORS: ReservedAllocators = ReservedAllocators {
    n_bump_pointer: 1,
    ..ReservedAllocators::DEFAULT
};

lazy_static! {
    pub static ref ALLOCATOR_MAPPING: EnumMap<AllocationSemantics, AllocatorSelector> = {
        let mut map = create_allocator_mapping(RESERVED_ALLOCATORS, true);
        map[AllocationSemantics::Default] = AllocatorSelector::BumpPointer(0);
        map
    };
}

pub fn regional_mutator_prepare<VM: VMBinding>(m: &mut Mutator<VM>, tls: VMWorkerThread) {
    m.barrier.flush();

    if m.plan.concurrent().unwrap().current_pause() == Some(Pause::InitialMark) {
        m.reset_nonmoving_allocator();
        reset_bump_allocator(m);
    }
    common_prepare_func(m, tls);
}

pub fn regional_mutator_release<VM: VMBinding>(m: &mut Mutator<VM>, tls: VMWorkerThread) {
    // TLABs may point into evacuated regions.
    reset_bump_allocator(m);
    common_release_func(m, tls);
}

/// Drops the region space TLAB.
fn reset_bump_allocator<VM: VMBinding>(m: &mut Mutator<VM>) {
    unsafe {
        m.allocators
            .get_allocator_mut(m.config.allocator_mapping[AllocationSemantics::Default])
    }
    .downcast_mut::<BumpAllocator<VM>>()
    .unwrap()
    .reset();
}

pub fn create_regional_mutator<VM: VMBinding>(
    tls: VMMutatorThread,
    mmtk: &'static MMTK<VM>,
) -> Mutator<VM> {
    let plan = mmtk.get_plan().downcast_ref::<Regional<VM>>().unwrap();
    let config = MutatorConfig {
        allocator_mapping: &ALLOCATOR_MAPPING,
        space_mapping: Box::new({
            let mut v = create_space_mapping(RESERVED_ALLOCATORS, true, plan);
            v.push((AllocatorSelector::BumpPointer(0), &plan.regions));
            v
        }),
        prepare_func: &regional_mutator_prepare,
        release_func: &regional_mutator_release,
    };
    let barrier: Box<dyn Barrier<VM>> = if plan.satb {
        let mut satb = SATBBarrier::new(RegionalSatbSemantics::<VM>::new(mmtk, tls));
        // The semantics checks for a running mark.
        satb.set_weak_ref_barrier_enabled(true);
        Box::new(satb)
    } else {
        card_barrier(mmtk)
    };
    MutatorBuilder::new(tls, mmtk, config)
        .barrier(barrier)
        .build()
}

#[cfg(feature = "regional_cards")]
fn card_barrier<VM: VMBinding>(_mmtk: &'static MMTK<VM>) -> Box<dyn Barrier<VM>> {
    use super::barrier::RegionalCardSemantics;
    use crate::plan::barriers::CardMarkingBarrier;
    Box::new(CardMarkingBarrier::new(RegionalCardSemantics::<VM>::new()))
}

#[cfg(not(feature = "regional_cards"))]
fn card_barrier<VM: VMBinding>(_mmtk: &'static MMTK<VM>) -> Box<dyn Barrier<VM>> {
    unreachable!("Regional uses the SATB barrier without `regional_cards`")
}
