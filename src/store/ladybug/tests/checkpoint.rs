use super::*;

#[test]
fn a_fresh_store_has_nothing_to_flush() {
    let dirty = Dirty::default();
    assert!(!dirty.is_set());
    assert!(!dirty.take());
}

#[test]
fn taking_the_flag_clears_it_so_one_checkpoint_answers_for_many_writes() {
    let dirty = Dirty::default();
    dirty.mark();
    dirty.mark();

    assert!(dirty.take(), "the flag was set, so taking it reports true");
    assert!(!dirty.is_set(), "and leaves nothing behind");
    assert!(!dirty.take(), "a second take has nothing to report");
}

#[test]
fn a_write_during_a_checkpoint_is_not_swallowed() {
    let dirty = Dirty::default();
    dirty.mark();

    // The checkpoint takes the flag first, then a write lands while the
    // engine is still flushing. That write must survive the clear.
    let _flushing = dirty.take();
    dirty.mark();

    assert!(dirty.is_set());
}
