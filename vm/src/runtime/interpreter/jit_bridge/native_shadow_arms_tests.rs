use super::keep_loop_splice_caller_lost_class;

#[test]
fn keep_loop_splice_caller_allows_unguarded_nested_splice() {
    assert_eq!(keep_loop_splice_caller_lost_class(0, Some(6), true, true, &[0]), None);
    assert_eq!(keep_loop_splice_caller_lost_class(0, Some(6), true, false, &[0]), Some(6));
    assert_eq!(keep_loop_splice_caller_lost_class(0, Some(6), true, false, &[6]), None);
}
