// GITHUB-CI: MMTK_PLAN=SemiSpace

use super::mock_test_prelude::*;
use crate::plan::AllocationSemantics;
use crate::util::options::{GCTriggerSelector, PlanSelector};

#[test]
pub fn decommit_semispace_monotone_copy_space() {
    with_mockvm(
        default_setup,
        || {
            const MB: usize = 1024 * 1024;
            let fixture = MutatorFixture::create_with_builder(|b| {
                b.options.plan.set(PlanSelector::SemiSpace);
                b.options
                    .gc_trigger
                    .set(GCTriggerSelector::FixedHeapSize(64 * MB));
                b.options.threads.set(2);
                b.options.uncommit.set(true);
                b.options.uncommit_delay_ms.set(60_000);
            });

            // Allocate and poison 4 MiB in the active CopySpace.
            for _ in 0..4096 {
                let addr = memory_manager::alloc(
                    fixture.mutator(),
                    1024,
                    8,
                    0,
                    AllocationSemantics::Default,
                );
                assert!(!addr.is_zero());
                unsafe { std::ptr::write_bytes(addr.to_mut_ptr::<u8>(), 0xCC, 1024) };
                let obj = <MockVM as VMBinding>::VMObjectModel::object_start_to_ref(addr);
                memory_manager::post_alloc(
                    fixture.mutator(),
                    obj,
                    1024,
                    AllocationSemantics::Default,
                );
            }

            // Flip spaces and reset old from-space via GC.
            assert!(memory_manager::handle_user_collection_request(
                fixture.mmtk(),
                fixture.mutator_tls(),
                true,
            ));

            // With 60 s delay, normal pass must NOT decommit yet but must report >= 3 MiB pending.
            let gated = fixture.mmtk().decommit_idle_memory();
            assert_eq!(gated.decommitted_bytes, 0);
            assert!(
                gated.pending_bytes >= 3 * MB,
                "expected >= 3 MiB pending in reset CopySpace, got {}",
                gated.pending_bytes
            );

            // Force immediate decommit (delay = 0) and confirm full tail release
            let forced = fixture
                .mmtk()
                .decommit_idle_memory_with_delay(std::time::Duration::ZERO);
            assert!(
                forced.decommitted_bytes >= 3 * MB,
                "expected >= 3 MiB decommitted from CopySpace, got {}",
                forced.decommitted_bytes
            );
            assert_eq!(forced.pending_bytes, 0);

            let repeat = memory_manager::decommit_idle_memory_force(fixture.mmtk());
            assert_eq!(repeat, 0, "must not double-decommit");

            // Flip back into the decommitted CopySpace and verify newly allocated pages are zeroed
            assert!(memory_manager::handle_user_collection_request(
                fixture.mmtk(),
                fixture.mutator_tls(),
                true,
            ));
            for _ in 0..2048 {
                let addr = memory_manager::alloc(
                    fixture.mutator(),
                    1024,
                    8,
                    0,
                    AllocationSemantics::Default,
                );
                let slice = unsafe { std::slice::from_raw_parts(addr.to_ptr::<u8>(), 1024) };
                assert!(
                    slice.iter().all(|&b| b == 0),
                    "re-allocated CopySpace memory must be zeroed after decommit"
                );
                let obj = <MockVM as VMBinding>::VMObjectModel::object_start_to_ref(addr);
                memory_manager::post_alloc(
                    fixture.mutator(),
                    obj,
                    1024,
                    AllocationSemantics::Default,
                );
            }
        },
        no_cleanup,
    )
}
