use super::*;
use crate::core::id::{NodeId, VersionId};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Mock observer that counts events
struct CountingObserver {
    count: AtomicUsize,
}

impl StorageObserver for CountingObserver {
    fn on_event(&self, _event: &StorageEvent) -> Result<()> {
        self.count.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

/// Mock observer that only cares about anchors
struct AnchorOnlyObserver {
    count: AtomicUsize,
}

impl StorageObserver for AnchorOnlyObserver {
    fn on_event(&self, _event: &StorageEvent) -> Result<()> {
        self.count.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn interested_in(&self, event: &StorageEvent) -> bool {
        event.is_anchor_event()
    }
}

/// Mock observer that collects events
struct CollectingObserver {
    events: Mutex<Vec<StorageEvent>>,
}

impl StorageObserver for CollectingObserver {
    fn on_event(&self, event: &StorageEvent) -> Result<()> {
        self.events.lock().unwrap().push(event.clone());
        Ok(())
    }
}

#[test]
fn test_notify_observers() {
    let observer = Arc::new(CountingObserver {
        count: AtomicUsize::new(0),
    });

    let observers: Vec<Observer> = vec![Arc::clone(&observer) as Observer];

    let event = StorageEvent::NodeAnchorCreated {
        version_id: VersionId::new(1).unwrap(),
        node_id: NodeId::new(1).unwrap(),
        timestamp: 1000.into(),
    };

    notify_observers(&observers, &event);

    assert_eq!(observer.count.load(Ordering::SeqCst), 1);
}

#[test]
fn test_multiple_observers() {
    let observer1 = Arc::new(CountingObserver {
        count: AtomicUsize::new(0),
    });
    let observer2 = Arc::new(CountingObserver {
        count: AtomicUsize::new(0),
    });

    let observers: Vec<Observer> = vec![
        Arc::clone(&observer1) as Observer,
        Arc::clone(&observer2) as Observer,
    ];

    let event = StorageEvent::NodeAnchorCreated {
        version_id: VersionId::new(1).unwrap(),
        node_id: NodeId::new(1).unwrap(),
        timestamp: 1000.into(),
    };

    notify_observers(&observers, &event);

    assert_eq!(observer1.count.load(Ordering::SeqCst), 1);
    assert_eq!(observer2.count.load(Ordering::SeqCst), 1);
}

#[test]
fn test_filtered_observer() {
    let anchor_observer = Arc::new(AnchorOnlyObserver {
        count: AtomicUsize::new(0),
    });

    let observers: Vec<Observer> = vec![Arc::clone(&anchor_observer) as Observer];

    // Send anchor event - should be counted
    let anchor_event = StorageEvent::NodeAnchorCreated {
        version_id: VersionId::new(1).unwrap(),
        node_id: NodeId::new(1).unwrap(),
        timestamp: 1000.into(),
    };
    notify_observers(&observers, &anchor_event);
    assert_eq!(anchor_observer.count.load(Ordering::SeqCst), 1);

    // Send version event - should be filtered out
    let version_event = StorageEvent::NodeVersionCreated {
        version_id: VersionId::new(2).unwrap(),
        node_id: NodeId::new(1).unwrap(),
        timestamp: 2000.into(),
        is_anchor: false,
    };
    notify_observers(&observers, &version_event);
    assert_eq!(anchor_observer.count.load(Ordering::SeqCst), 1); // Still 1
}

#[test]
fn test_event_timestamp() {
    let event = StorageEvent::NodeAnchorCreated {
        version_id: VersionId::new(1).unwrap(),
        node_id: NodeId::new(1).unwrap(),
        timestamp: 12345.into(),
    };

    assert_eq!(event.timestamp().wallclock(), 12345);
}

#[test]
fn test_event_collection() {
    let collector = Arc::new(CollectingObserver {
        events: Mutex::new(Vec::new()),
    });

    let observers: Vec<Observer> = vec![Arc::clone(&collector) as Observer];

    let event1 = StorageEvent::NodeAnchorCreated {
        version_id: VersionId::new(1).unwrap(),
        node_id: NodeId::new(1).unwrap(),
        timestamp: 1000.into(),
    };
    let event2 = StorageEvent::NodeAnchorCreated {
        version_id: VersionId::new(2).unwrap(),
        node_id: NodeId::new(2).unwrap(),
        timestamp: 2000.into(),
    };

    notify_observers(&observers, &event1);
    notify_observers(&observers, &event2);

    let collected = collector.events.lock().unwrap();
    assert_eq!(collected.len(), 2);
    assert_eq!(collected[0], event1);
    assert_eq!(collected[1], event2);
}

#[test]
#[should_panic(expected = "Observer panic!")]
fn test_notify_observers_propagates_panic() {
    // 💣 Risk: A panicking observer crashes the storage operation.
    // This test confirms the current behavior (fail-fast).

    struct PanickingObserver;

    impl StorageObserver for PanickingObserver {
        fn on_event(&self, _event: &StorageEvent) -> Result<()> {
            panic!("Observer panic!");
        }
    }

    let observer = Arc::new(PanickingObserver);
    let observers: Vec<Observer> = vec![observer as Observer];

    let event = StorageEvent::NodeAnchorCreated {
        version_id: VersionId::new(1).unwrap(),
        node_id: NodeId::new(1).unwrap(),
        timestamp: 1000.into(),
    };

    notify_observers(&observers, &event);
}
