use crate::core::changefeed::{ChangeFeedQuery, ChangeRecord};
use crate::core::changefeed_subscription::{ChangeFilter, Subscription};
use crate::core::error::Result;
use crate::core::temporal::{TIMESTAMP_MAX, Timestamp};
use crate::{AletheiaDB, PropertyMap};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

fn pull(db: &AletheiaDB, cursor: Option<String>) -> Vec<ChangeRecord> {
    let mut query = ChangeFeedQuery::new(Timestamp::from(0), TIMESTAMP_MAX, 1_000);
    query.cursor = cursor;
    db.list_changes(&query).unwrap().changes
}

/// Subscribe while a commit has its timestamp but is not in storage yet. That commit
/// found no subscriber, so it is never delivered live: the subscription must not exist
/// until `list_changes` can see the commit.
fn assert_waits_for_in_flight_commit(subscribe: fn(&AletheiaDB) -> Result<Subscription>) {
    let db = Arc::new(AletheiaDB::new().unwrap());

    // The commit parks on this lock, after it has taken its timestamp.
    let parked = db.historical.write();
    let writer = {
        let db = Arc::clone(&db);
        std::thread::spawn(move || db.create_node("InFlight", PropertyMap::new()).unwrap())
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    while !db.current_timestamp.commit_in_flight() {
        assert!(Instant::now() < deadline, "the commit never took a stamp");
        std::thread::yield_now();
    }

    let (tx, rx) = mpsc::channel();
    let subscriber = {
        let db = Arc::clone(&db);
        std::thread::spawn(move || {
            let sub = subscribe(&db).unwrap();
            tx.send(()).unwrap();
            let caught_up = pull(&db, None);
            (sub, caught_up)
        })
    };
    let returned_early = rx.recv_timeout(Duration::from_millis(200)).is_ok();
    drop(parked);
    let in_flight = writer.join().unwrap();
    let (sub, caught_up) = subscriber.join().unwrap();

    assert!(
        !returned_early,
        "subscribed while a commit was neither visible nor due for delivery"
    );
    let ids: Vec<u64> = caught_up.iter().map(|r| r.entity_id).collect();
    assert_eq!(ids, [in_flight.as_u64()], "catch-up sees the commit");

    // The anchor is after that commit, and the next commit is above it and live.
    let anchor = sub.resume_token();
    assert!(anchor.is_some());
    assert!(pull(&db, anchor.clone()).is_empty());
    let next = db.create_node("Next", PropertyMap::new()).unwrap();
    let live: Vec<u64> = sub.poll().iter().map(|r| r.entity_id).collect();
    assert_eq!(live, [next.as_u64()]);
    let resumed: Vec<u64> = pull(&db, anchor).iter().map(|r| r.entity_id).collect();
    assert_eq!(resumed, [next.as_u64()]);
}

#[test]
fn subscribe_waits_for_a_commit_in_flight() {
    assert_waits_for_in_flight_commit(|db| db.subscribe_changes(ChangeFilter::all()));
}

#[test]
fn subscribe_for_principal_waits_for_a_commit_in_flight() {
    assert_waits_for_in_flight_commit(|db| {
        db.subscribe_changes_for_principal(Some("agent"), ChangeFilter::all())
    });
}

#[test]
fn subscribe_survives_a_poisoned_commit_clock() {
    let db = AletheiaDB::new().unwrap();
    db.create_node("Before", PropertyMap::new()).unwrap();
    db.current_timestamp.poison_for_test();

    let sub = db.subscribe_changes(ChangeFilter::all()).unwrap();
    assert!(pull(&db, sub.resume_token()).is_empty());
}
