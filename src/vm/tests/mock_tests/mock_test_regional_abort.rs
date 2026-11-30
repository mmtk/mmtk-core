// GITHUB-CI: MMTK_PLAN=Regional
// GITHUB-CI: FEATURES=vo_bit

//! Copy-forward aborts must keep the graph intact, and the heap must recover.
//!
//! The first two PGCs get only two survivor regions (`TEST_CAPPED_PGCS`), so they abort. The heap
//! has room to evacuate the kept regions later.

use super::mock_test_prelude::*;
use super::regional_test_heap::*;
use crate::plan::AllocationSemantics;
use std::sync::atomic::Ordering;

#[test]
pub fn regional_abort() {
    RegionalVM::with_mockvm(
        setup,
        || {
            const MB: usize = 1024 * 1024;
            let fixture = create_fixture(64 * MB, |_| {});
            let plan = plan(&fixture);
            crate::policy::regionspace::TEST_CAPPED_PGCS.store(2, Ordering::SeqCst);
            init_roots(1024);
            // 1024 trees * 96 nodes * 64 bytes = 6 MiB.
            let forest = Forest {
                first_root: 0,
                trees: 1024,
                nodes: 96,
            };
            forest.build(&fixture, AllocationSemantics::Default);
            forest.verify();
            let mut rng = Rng(42);
            churn(&fixture, &forest, 64 * MB, 1000, &mut rng, || {
                forest.verify();
            });
            forest.verify();
            let aborts = plan.regions.abort_count.load(Ordering::SeqCst);
            info!("copy-forward aborts: {}", aborts);
            assert!(aborts > 0, "no copy-forward abort happened");
        },
        no_cleanup,
    )
}
