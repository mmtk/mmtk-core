// GITHUB-CI: MMTK_PLAN=Regional
// GITHUB-CI: FEATURES=vo_bit

//! PGCs with SATB. See `pgc_test`.

use super::mock_test_prelude::*;
use super::regional_test_heap::*;

#[test]
pub fn regional_satb_pgc() {
    RegionalVM::with_mockvm(setup, || pgc_test(true), no_cleanup)
}
