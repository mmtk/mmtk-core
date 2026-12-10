// GITHUB-CI: MMTK_PLAN=ConcurrentGenImmix

use super::congenimmix_test_util::*;
use super::mock_test_prelude::*;
use crate::plan::AllocationSemantics;
use crate::plan::Pause;

/// Objects allocated with `NonMoving` and `Los` semantics, written without the barrier slow
/// path while their unlog bit is clear, keep their nursery referents alive, also when allocated
/// during concurrent marking.
#[test]
pub fn congenimmix_nonmoving() {
    ConcurrentGenImmixVM::with_mockvm(
        setup,
        || {
            const MB: usize = 1024 * 1024;
            // Short: each LOS node takes a whole page.
            const LIST: usize = 200;
            const STEPS: usize = 100_000;
            const GARBAGE_BYTES: usize = 128;
            const KEEP: usize = 2;
            const KEEP_MAX: usize = 16_000;
            let fixture = create_fixture(8 * MB, MB, |builder| {
                builder.options.congenimmix_concurrent_mark.set(true);
                builder.options.concurrent_threads.set(1);
                builder.options.congenimmix_concurrent_level.set(1);
            });
            let congenimmix = plan(&fixture);

            let root = alloc(&fixture, NODE_BYTES, None, 0, AllocationSemantics::Immortal);
            register_root(&fixture, root);
            let nonmoving = alloc(
                &fixture,
                NODE_BYTES,
                None,
                0,
                AllocationSemantics::NonMoving,
            );
            write_next(&fixture, root, Some(nonmoving));
            build_list(&fixture, nonmoving, LIST);
            check_list(nonmoving, LIST);

            let keep_root = alloc(&fixture, NODE_BYTES, None, 0, AllocationSemantics::Immortal);
            register_root(&fixture, keep_root);
            let mut kept = 0;
            let mut pauses: Vec<Pause> = vec![];
            let mut seed: usize = 4242;
            for step in 0..STEPS {
                let o = alloc(
                    &fixture,
                    GARBAGE_BYTES,
                    None,
                    step,
                    AllocationSemantics::Default,
                );
                if step % KEEP == 0 {
                    if kept == KEEP_MAX {
                        write_next(&fixture, keep_root, None);
                        kept = 0;
                    }
                    write_next(&fixture, o, next(keep_root));
                    write_next(&fixture, keep_root, Some(o));
                    kept += 1;
                }

                // Every few steps, replace a list node by a fresh NonMoving or LOS node whose
                // `next` points to a fresh nursery node: `a -> b -> c` becomes
                // `a -> f -> y -> c`, minus one of the payload-carrying nodes.
                if step % 16 == 0 {
                    seed = seed
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    let depth = (seed >> 33) % (LIST - 2);
                    let semantics = if (seed >> 20) & 3 != 0 {
                        AllocationSemantics::NonMoving
                    } else {
                        AllocationSemantics::Los
                    };
                    let f = alloc(&fixture, NODE_BYTES, None, 0, semantics);
                    let mut a = next(nonmoving).unwrap();
                    for _ in 0..depth {
                        a = next(a).unwrap();
                    }
                    let b = next(a).unwrap();
                    unsafe {
                        (f.to_raw_address() + 16usize).store::<usize>(payload(b));
                    }
                    write_next(&fixture, f, next(b));
                    write_next(&fixture, a, Some(f));
                }

                if let Some(p) = congenimmix.last_pause() {
                    if pauses.last() != Some(&p) {
                        pauses.push(p);
                    }
                }
                if step % 1000 == 0 {
                    check_list(nonmoving, LIST);
                }
            }
            check_list(nonmoving, LIST);
            info!("Pause transitions: {:?}", pauses);
            assert!(pauses.contains(&Pause::Nursery), "{:?}", pauses);
        },
        no_cleanup,
    )
}
