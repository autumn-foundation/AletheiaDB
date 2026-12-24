use super::*;
use crate::storage::wal::LSN;

fn frame(lsns: std::ops::RangeInclusive<u64>) -> Vec<PendingEntry> {
    lsns.map(|l| PendingEntry::new_async(LSN(l), vec![1]))
        .collect()
}

fn lsns(frame: &[PendingEntry]) -> Vec<u64> {
    frame.iter().map(|e| e.lsn.0).collect()
}

#[test]
fn holds_one_whole_frame_until_it_is_taken() {
    let slot = OversizedFrameSlot::default();
    assert_eq!(slot.len(), 0);
    assert!(slot.try_put(frame(1..=3)).is_ok());
    assert_eq!(slot.len(), 3);

    // I2: a second frame comes back whole.
    match slot.try_put(frame(4..=5)) {
        Err(PutRefused::Occupied(refused)) => assert_eq!(lsns(&refused), [4, 5]),
        _ => panic!("an occupied slot must return the frame"),
    }

    // I1: a drain takes the whole first frame, and the slot is free again.
    assert_eq!(lsns(&slot.take()), [1, 2, 3]);
    assert!(slot.take().is_empty());
    assert!(slot.try_put(frame(4..=5)).is_ok());
}

#[test]
fn close_refuses_new_frames_and_keeps_the_accepted_one() {
    let slot = OversizedFrameSlot::default();
    assert!(slot.try_put(frame(1..=2)).is_ok());
    slot.close();
    assert!(matches!(
        slot.try_put(frame(3..=4)),
        Err(PutRefused::Closed)
    ));
    assert_eq!(lsns(&slot.take()), [1, 2]);
    // Closed wins over free.
    assert!(matches!(
        slot.try_put(frame(3..=4)),
        Err(PutRefused::Closed)
    ));
}
