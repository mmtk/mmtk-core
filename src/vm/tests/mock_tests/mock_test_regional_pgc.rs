// GITHUB-CI: MMTK_PLAN=Regional

//! PGCs with card marking (`regional_cards`), or SATB without it. See `pgc_test`.

use super::mock_test_prelude::*;
use super::regional_test_heap::*;

#[test]
pub fn regional_pgc() {
    RegionalVM::with_mockvm(setup, || pgc_test(false), no_cleanup)
}
