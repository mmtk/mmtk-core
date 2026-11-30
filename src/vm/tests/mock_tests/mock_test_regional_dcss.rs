// GITHUB-CI: MMTK_PLAN=Regional
// GITHUB-CI: FEATURES=vo_bit

//! After a GMP, defragmentation evacuates sparse old regions and keeps dense ones. One sparse
//! region per age may stay.

use super::mock_test_prelude::*;
use super::regional_test_heap::*;
use crate::plan::AllocationSemantics;
use crate::policy::regionspace::{flags, Region};
use crate::util::ObjectReference;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;

const DENSE: usize = 80 * 1024; // 80K * 64 bytes = 5 MiB
const SPARSE: usize = 80 * 1024;

#[test]
pub fn regional_dcss() {
    RegionalVM::with_mockvm(
        setup,
        || {
            const MB: usize = 1024 * 1024;
            let fixture = create_fixture(64 * MB, |builder| {
                builder.options.regional_core_sampling_percent.set(0);
                // Dense regions are ~92% live, so a 20% target excludes them.
                builder
                    .options
                    .regional_fragmentation_target_percent
                    .set(20);
            });
            let plan = plan(&fixture);
            init_roots(DENSE + SPARSE);
            let forest = Forest {
                first_root: 0,
                trees: 1,
                nodes: 1,
            };
            let mut rng = Rng(7);
            let objects = |range: std::ops::Range<usize>| -> Vec<ObjectReference> {
                range.filter_map(get_root).collect()
            };
            let tenure = |rng: &mut Rng| {
                // Churn until everything is old.
                churn(&fixture, &forest, 200 * MB, usize::MAX, rng, || {});
            };

            for i in 0..DENSE {
                let o = alloc_object(&fixture, i, Forest::FIELDS, AllocationSemantics::Default);
                set_root(i, Some(o));
            }
            set_root(0, None);
            tenure(&mut rng);
            for i in DENSE..DENSE + SPARSE {
                let o = alloc_object(&fixture, i, Forest::FIELDS, AllocationSemantics::Default);
                set_root(i, Some(o));
            }
            tenure(&mut rng);

            let mut per_region: HashMap<Region, (usize, usize)> = HashMap::new();
            for o in objects(1..DENSE) {
                per_region.entry(Region::containing(o)).or_default().0 += 1;
            }
            for o in objects(DENSE..DENSE + SPARSE) {
                per_region.entry(Region::containing(o)).or_default().1 += 1;
            }
            let dense_regions: HashSet<Region> = per_region
                .iter()
                .filter(|(_, (d, s))| *d > 10 * *s)
                .map(|(r, _)| *r)
                .collect();
            let sparse_regions: HashSet<Region> = per_region
                .iter()
                .filter(|(_, (d, s))| *s > 10 * *d)
                .map(|(r, _)| *r)
                .collect();
            info!(
                "{} dense and {} sparse regions",
                dense_regions.len(),
                sparse_regions.len()
            );
            assert!(dense_regions.len() >= 4 && sparse_regions.len() >= 4);

            // Make the sparse regions 90% garbage.
            for i in DENSE..DENSE + SPARSE {
                if i % 10 != 0 {
                    set_root(i, None);
                }
            }
            let dense_before: Vec<(usize, ObjectReference)> = (1..DENSE)
                .map(|i| (i, get_root(i).unwrap()))
                .filter(|(_, o)| dense_regions.contains(&Region::containing(*o)))
                .collect();

            // Measure live bytes with a GMP.
            let final_marks = plan.stats.final_mark.load(Ordering::SeqCst);
            plan.request_gmp_kickoff();
            while plan.stats.final_mark.load(Ordering::SeqCst) == final_marks {
                churn(&fixture, &forest, 4 * MB, usize::MAX, &mut rng, || {});
            }
            let measured = sparse_regions
                .iter()
                .filter(|r| r.has_flag(flags::LIVE_KNOWN))
                .count();
            info!("{} sparse regions have known live bytes", measured);

            // Within 20 PGCs, sparse objects move, except one region per age.
            let sparse_before: Vec<ObjectReference> = objects(DENSE..DENSE + SPARSE)
                .into_iter()
                .filter(|o| sparse_regions.contains(&Region::containing(*o)))
                .collect();
            // Regions that still hold an unmoved sparse object, by age.
            let unmoved = || {
                let now: HashSet<ObjectReference> =
                    objects(DENSE..DENSE + SPARSE).into_iter().collect();
                let regions: HashSet<Region> = sparse_before
                    .iter()
                    .filter(|o| now.contains(o))
                    .map(|o| Region::containing(*o))
                    .collect();
                let mut by_age: HashMap<u8, usize> = HashMap::new();
                for r in regions {
                    *by_age.entry(r.age()).or_default() += 1;
                }
                by_age
            };
            let start = plan.stats.nursery.load(Ordering::SeqCst);
            while unmoved().values().any(|&n| n > 1) {
                let pgcs = plan.stats.nursery.load(Ordering::SeqCst) - start;
                assert!(
                    pgcs <= 20,
                    "sparse regions left after {} PGCs, by age: {:?}",
                    pgcs,
                    unmoved()
                );
                churn(&fixture, &forest, MB, usize::MAX, &mut rng, || {});
            }
            info!(
                "sparse regions evacuated after {} PGCs",
                plan.stats.nursery.load(Ordering::SeqCst) - start
            );

            // Dense objects did not move.
            for (i, o) in dense_before {
                assert_eq!(get_root(i), Some(o), "dense object {i} was moved");
                check_object(o, Some(i));
            }
            for i in 1..DENSE {
                check_object(get_root(i).unwrap(), Some(i));
            }
            for i in (DENSE..DENSE + SPARSE).step_by(10) {
                check_object(get_root(i).unwrap(), Some(i));
            }
        },
        no_cleanup,
    )
}
