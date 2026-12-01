#[test]
fn bug2807_final_step() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    for mode in "changed merge landed actions missing-id metadata deadline red persistent refused"
        .split_whitespace()
    {
        super::exercise_merge_fault(mode);
    }
}
