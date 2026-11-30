// GITHUB-CI: MMTK_PLAN=Regional
// GITHUB-CI: FEATURES=vo_bit

//! Concurrent GMP with SATB. See `gmp_test`.

use super::mock_test_prelude::*;
use super::regional_test_heap::*;

#[test]
pub fn regional_satb_gmp_concurrent() {
    RegionalVM::with_mockvm(setup, || gmp_test(true, true), no_cleanup)
}
