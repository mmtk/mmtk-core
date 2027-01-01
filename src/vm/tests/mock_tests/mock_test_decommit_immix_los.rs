// GITHUB-CI: MMTK_PLAN=Immix

use super::mock_test_prelude::*;
use crate::plan::AllocationSemantics;
use crate::util::options::{GCTriggerSelector, PlanSelector};
use std::time::{Duration, Instant};

#[test]
pub fn decommit_immix_and_los_idle_delay_and_zeroing() {
    with_mockvm(
        default_setup,
        || {
            const MB: usize = 1024 * 1024;
            let fixture = MutatorFixture::create_with_builder(|b| {
                b.options.plan.set(PlanSelector::Immix);
                b.options
                    .gc_trigger
                    .set(GCTriggerSelector::FixedHeapSize(64 * MB));
                b.options.threads.set(2);
                b.options.uncommit.set(true);
                b.options.uncommit_delay_ms.set(120);
            });

            // Allocate and poison several MiB in ImmixSpace + several multi-page LOS objects.
            for _ in 0..4096 {
                let addr = memory_manager::alloc(
                    fixture.mutator(),
                    1024,
                    8,
                    0,
                    AllocationSemantics::Default,
                );
                assert!(!addr.is_zero());
                unsafe { std::ptr::write_bytes(addr.to_mut_ptr::<u8>(), 0xA5, 1024) };
                let obj = <MockVM as VMBinding>::VMObjectModel::object_start_to_ref(addr);
                memory_manager::post_alloc(
                    fixture.mutator(),
                    obj,
                    1024,
                    AllocationSemantics::Default,
                );
            }
            for _ in 0..8 {
                let sz = 64 * 1024;
                let addr =
                    memory_manager::alloc(fixture.mutator(), sz, 8, 0, AllocationSemantics::Los);
                assert!(!addr.is_zero());
                unsafe { std::ptr::write_bytes(addr.to_mut_ptr::<u8>(), 0x5A, sz) };
                let obj = <MockVM as VMBinding>::VMObjectModel::object_start_to_ref(addr);
                memory_manager::post_alloc(fixture.mutator(), obj, sz, AllocationSemantics::Los);
            }

            let ran = memory_manager::handle_user_collection_request(
                fixture.mmtk(),
                fixture.mutator_tls(),
                true,
            );
            assert!(ran, "user GC must run");

            // Immediately after GC (< 120 ms), nothing should be decommitted yet, and pending
            // committed free memory must be > 4 MiB.
            let immediate = fixture.mmtk().decommit_idle_memory();
            assert_eq!(
                immediate.decommitted_bytes, 0,
                "must not decommit before uncommit_delay_ms elapses"
            );
            assert!(
                immediate.pending_bytes >= 3 * MB,
                "expected >= 3 MiB pending decommit, got {}",
                immediate.pending_bytes
            );

            // Wait for the background `mmtk-uncommit` thread to decommit automatically without
            // calling `decommit_idle_memory` manually.
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut auto_decommitted = 0usize;
            while Instant::now() < deadline {
                auto_decommitted = memory_manager::total_decommitted_bytes(fixture.mmtk());
                if auto_decommitted >= 3 * MB {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(
                auto_decommitted >= 3 * MB,
                "background mmtk-uncommit thread should automatically release >= 3 MiB, got {auto_decommitted}"
            );

            let second = fixture.mmtk().decommit_idle_memory();
            assert_eq!(second.decommitted_bytes, 0, "must not double-decommit");
            assert_eq!(second.pending_bytes, 0, "no pending extents should remain");

            for _ in 0..4096 {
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
                    "re-allocated Immix memory must be zeroed after decommit"
                );
                let obj = <MockVM as VMBinding>::VMObjectModel::object_start_to_ref(addr);
                memory_manager::post_alloc(
                    fixture.mutator(),
                    obj,
                    1024,
                    AllocationSemantics::Default,
                );
            }
            for _ in 0..8 {
                let sz = 64 * 1024;
                let addr =
                    memory_manager::alloc(fixture.mutator(), sz, 8, 0, AllocationSemantics::Los);
                let slice = unsafe { std::slice::from_raw_parts(addr.to_ptr::<u8>(), sz) };
                assert!(
                    slice.iter().all(|&b| b == 0),
                    "re-allocated LOS memory must be zeroed after decommit"
                );
                let obj = <MockVM as VMBinding>::VMObjectModel::object_start_to_ref(addr);
                memory_manager::post_alloc(fixture.mutator(), obj, sz, AllocationSemantics::Los);
            }
        },
        no_cleanup,
    )
}
