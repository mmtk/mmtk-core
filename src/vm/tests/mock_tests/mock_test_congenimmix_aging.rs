// GITHUB-CI: MMTK_PLAN=ConcurrentGenImmix

use super::congenimmix_test_util::*;
use super::mock_test_prelude::*;
use crate::plan::AllocationSemantics;
use crate::policy::space::Space;

/// A list survives many scavenges, ages, and is eventually tenured.
#[test]
pub fn congenimmix_aging() {
    ConcurrentGenImmixVM::with_mockvm(
        setup,
        || {
            const MB: usize = 1024 * 1024;
            const LIST: usize = 10_000;
            const GARBAGE: usize = 100_000;
            const GARBAGE_BYTES: usize = 256;
            let fixture = create_fixture(16 * MB, MB, |_| {});
            let congenimmix = plan(&fixture);

            let root = alloc(&fixture, NODE_BYTES, None, 0, AllocationSemantics::Immortal);
            register_root(&fixture, root);
            build_list(&fixture, root, LIST);
            check_list(root, LIST);

            for i in 0..GARBAGE {
                alloc(
                    &fixture,
                    GARBAGE_BYTES,
                    None,
                    i,
                    AllocationSemantics::Default,
                );
                if i % 500 == 0 {
                    check_list(root, LIST);
                }
            }
            let nodes = check_list(root, LIST);
            let tenured = nodes
                .iter()
                .filter(|o| congenimmix.tenure.in_space(**o))
                .count();
            info!("{} of {} list nodes are tenured", tenured, LIST);
            assert!(tenured > 0, "no list node reached the tenure space");
        },
        no_cleanup,
    )
}
