use std::cell::Cell;

thread_local! {
    static SETTLE_HELD: Cell<Option<bool>> = const { Cell::new(None) };
}

/// Record, for this thread, if both indexes were held at `settle_adjacency`.
pub(crate) fn record_settle_held(held: bool) {
    SETTLE_HELD.with(|c| c.set(Some(held)));
}

/// Take the last value that `record_settle_held` gave on this thread.
pub(crate) fn take_settle_held() -> Option<bool> {
    SETTLE_HELD.with(Cell::take)
}
