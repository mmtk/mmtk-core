// GITHUB-CI: MMTK_PLAN=Regional
// GITHUB-CI: FEATURES=vo_bit

//! Copy-forward fills holes in old regions after a global mark.

use super::mock_test_prelude::*;
use super::regional_test_heap::*;
use crate::plan::AllocationSemantics;
use std::sync::atomic::Ordering;

#[test]
pub fn regional_holes() {
    RegionalVM::with_mockvm(
        setup,
        || {
            const MB: usize = 1024 * 1024;
            // Long dead runs make large holes.
            const RUN: usize = 64;
            const OBJECTS: usize = 192 * 1024;
            let fixture = create_fixture(64 * MB, |builder| {
                // Sample old regions so survivors fill holes of the same age.
                builder.options.regional_max_age.set(63);
                builder.options.regional_core_sampling_percent.set(7);
                builder.options.regional_dcss_budget_percent.set(0);
            });
            let plan = plan(&fixture);
            init_roots(OBJECTS);
            let forest = Forest {
                first_root: 0,
                trees: 1,
                nodes: 1,
            };
            let mut rng = Rng(11);
            for i in 0..OBJECTS {
                let o = alloc_object(&fixture, i, Forest::FIELDS, AllocationSemantics::Default);
                set_root(i, Some(o));
            }
            set_root(0, None); // The forest root.
            let live = |i: usize| i != 0 && (i / RUN) % 2 == 0;
            // Age objects, then drop every other run.
            churn(&fixture, &forest, 200 * MB, usize::MAX, &mut rng, || {});
            for i in (1..OBJECTS).filter(|&i| !live(i)) {
                set_root(i, None);
            }
            let taken = || {
                plan.regions
                    .destinations
                    .hole_bytes_taken
                    .load(Ordering::SeqCst)
            };
            for round in 0..4 {
                let final_marks = plan.stats.final_mark.load(Ordering::SeqCst);
                plan.request_gmp_kickoff();
                while plan.stats.final_mark.load(Ordering::SeqCst) == final_marks {
                    churn(&fixture, &forest, 4 * MB, usize::MAX, &mut rng, || {});
                }
                // These survivors are copied into holes.
                let first = OBJECTS + round * 4096;
                for i in 1..4096 {
                    if !live(i) {
                        let o = alloc_object(
                            &fixture,
                            first + i,
                            Forest::FIELDS,
                            AllocationSemantics::Default,
                        );
                        set_root(i, Some(o));
                    }
                }
                churn(&fixture, &forest, 100 * MB, usize::MAX, &mut rng, || {});
                for i in 1..4096 {
                    if !live(i) {
                        check_object(get_root(i).unwrap(), Some(first + i));
                        set_root(i, None);
                    }
                }
            }
            info!("{} bytes copied into holes", taken());
            assert!(taken() > 0, "no copy went into a hole");
            for i in (1..OBJECTS).filter(|&i| live(i)) {
                check_object(get_root(i).unwrap(), Some(i));
            }
        },
        no_cleanup,
    )
}
