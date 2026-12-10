use super::global::ConcurrentGenImmix;
use crate::plan::barriers::SATBBarrier;
use crate::plan::concurrent::Pause;
use crate::plan::congenimmix::barrier::ConcurrentGenImmixBarrierSemantics;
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

type BarrierType<VM> = SATBBarrier<ConcurrentGenImmixBarrierSemantics<VM>>;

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

fn barrier_mut<VM: VMBinding>(m: &mut Mutator<VM>) -> &mut BarrierType<VM> {
    m.barrier.downcast_mut::<BarrierType<VM>>().unwrap()
}

pub fn congenimmix_mutator_prepare<VM: VMBinding>(mutator: &mut Mutator<VM>, tls: VMWorkerThread) {
    let pause = mutator.plan.concurrent().unwrap().current_pause().unwrap();
    if pause == Pause::InitialMark {
        barrier_mut(mutator).set_weak_ref_barrier_enabled(true);
        // Allocators mark lines live and clear unlog bits when they take memory. This pause
        // turns on allocate-black and unlogs the old spaces, so drop the regions held now.
        mutator.reset_nonmoving_allocator();
        unsafe {
            mutator
                .allocators
                .get_allocator_mut(mutator.config.allocator_mapping[AllocationSemantics::Immortal])
        }
        .downcast_mut::<BumpAllocator<VM>>()
        .unwrap()
        .reset();
    }
    common_prepare_func(mutator, tls);
}

pub fn congenimmix_mutator_release<VM: VMBinding>(mutator: &mut Mutator<VM>, tls: VMWorkerThread) {
    let pause = mutator.plan.concurrent().unwrap().current_pause().unwrap();
    // The allocate space may have flipped: rebind and drop the old bump region.
    let congenimmix = mutator
        .plan
        .downcast_ref::<ConcurrentGenImmix<VM>>()
        .unwrap();
    let bump = unsafe {
        mutator
            .allocators
            .get_allocator_mut(mutator.config.allocator_mapping[AllocationSemantics::Default])
    }
    .downcast_mut::<BumpAllocator<VM>>()
    .unwrap();
    bump.rebind(congenimmix.allocate_space());
    if pause == Pause::FinalMark || pause == Pause::Full {
        barrier_mut(mutator).set_weak_ref_barrier_enabled(false);
    }
    common_release_func(mutator, tls);
}

pub fn create_congenimmix_mutator<VM: VMBinding>(
    tls: VMMutatorThread,
    mmtk: &'static MMTK<VM>,
) -> Mutator<VM> {
    let congenimmix = mmtk
        .get_plan()
        .downcast_ref::<ConcurrentGenImmix<VM>>()
        .unwrap();
    let config = MutatorConfig {
        allocator_mapping: &ALLOCATOR_MAPPING,
        space_mapping: Box::new({
            let mut vec = create_space_mapping(RESERVED_ALLOCATORS, true, congenimmix);
            vec.push((
                AllocatorSelector::BumpPointer(0),
                congenimmix.allocate_space(),
            ));
            vec
        }),
        prepare_func: &congenimmix_mutator_prepare,
        release_func: &congenimmix_mutator_release,
    };
    let mut mutator = MutatorBuilder::new(tls, mmtk, config)
        .barrier(Box::new(SATBBarrier::new(
            ConcurrentGenImmixBarrierSemantics::new(mmtk, tls),
        )))
        .build();
    barrier_mut(&mut mutator)
        .set_weak_ref_barrier_enabled(congenimmix.is_concurrent_marking_active());
    mutator
}
