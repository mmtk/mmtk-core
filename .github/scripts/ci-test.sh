. $(dirname "$0")/ci-common.sh

export RUST_BACKTRACE=1
# Run all tests with 1G heap
export MMTK_GC_TRIGGER=FixedHeapSize:1000000000

for_all_features "cargo test"

# target-specific features
if [[ $arch == "x86_64" && $os == "linux" ]]; then
    cargo test --features perf_counter
fi

ALL_PLANS=$(sed -n '/enum PlanSelector/,/}/p' src/util/options.rs | sed -e 's;//.*;;g' -e '/^$/d' -e 's/,//g' | xargs | grep -o '{.*}' | grep -o '\w\+')

# At the moment, OVC does not work with the mock VM tests.
# So we skip testing OVC entirely.
ALL_PLANS=$(echo -n "$ALL_PLANS" | sed '/OVC/d')

# Test with mock VM:
# - Find all the files that start with mock_test_
# - Run each file separately with cargo test, with the feature 'mock_test'
find ./src ./tests -type f -name "mock_test_*" | while read -r file; do
    t=$(basename -s .rs $file)

    # Get the required plans.
    # Some tests need to be run with multiple plans because
    # some bugs can only be reproduced in some plans but not others.
    PLANS=$(sed -n 's/^\/\/ *GITHUB-CI: *MMTK_PLAN=//p' $file | tr ',' '\n')
    if [[ $PLANS == 'all' ]]; then
        PLANS=$ALL_PLANS
    elif [[ -z $PLANS ]]; then
        PLANS=NoGC
    fi

    # Some tests need some features enabled.
    FEATURES=$(sed -n 's/^\/\/ *GITHUB-CI: *FEATURES=//p' $file)

    # Run the test with each plan it needs.
    for MMTK_PLAN in $PLANS; do
        if [[ $MMTK_PLAN == IncrementalMarkSweep && $FEATURES != *eager_sweeping* ]]; then continue; fi
        if [[ $MMTK_PLAN == Regional && $FEATURES != *vo_bit* ]]; then continue; fi
        if [[ $MMTK_PLAN == Regional ]]; then
            case $t in
                mock_test_conservatism|mock_test_gc|mock_test_allocate_nonmoving|\
                mock_test_is_in_mmtk_spaces|mock_test_allocate_align_offset|\
                mock_test_debug_get_object_info|mock_test_vm_layout_*) continue ;;
            esac
        fi
        env MMTK_PLAN=$MMTK_PLAN cargo test --features mock_test,"$FEATURES" -- $t;
    done
done

# Test the dummy VM
cargo test --manifest-path $dummyvm_toml
