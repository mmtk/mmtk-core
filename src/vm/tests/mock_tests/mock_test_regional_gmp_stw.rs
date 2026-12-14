// GITHUB-CI: MMTK_PLAN=Regional

//! Stop-the-world GMP. See `gmp_test`.

use super::mock_test_prelude::*;
use super::regional_test_heap::*;

#[test]
pub fn regional_gmp_stw() {
    RegionalVM::with_mockvm(setup, || gmp_test(false, false), no_cleanup)
}
