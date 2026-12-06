use super::*;
use std::sync::Arc;

#[test]
fn test_with_max_capacity_completes_and_honors_limit_via_subprocess() {
    use std::process::Command;
    use std::time::{Duration, Instant};

    let exe = std::env::current_exe().expect("failed to locate current test binary");
    let mut child = Command::new(exe)
        .args([
            "--ignored",
            "--exact",
            "core::interning::mutant_kill_tests::test_with_max_capacity_subprocess_helper",
        ])
        .spawn()
        .expect("failed to spawn subprocess for with_max_capacity test");

    // CI environments can be slow, so give it plenty of time (10s)
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                assert!(
                    status.success(),
                    "subprocess helper failed for StringInterner::with_max_capacity"
                );
                break;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("StringInterner::with_max_capacity did not complete");
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => panic!("failed while polling subprocess: {e}"),
        }
    }
}

#[test]
#[ignore]
fn test_with_max_capacity_subprocess_helper() {
    let interner = StringInterner::with_max_capacity(3);
    assert_eq!(interner.max_capacity(), 3);

    interner.intern("a").unwrap();
    interner.intern("b").unwrap();
    interner.intern("c").unwrap();
    assert!(interner.intern("d").is_err());
}

#[test]
#[allow(deprecated)]
fn test_with_str_returns_callback_result_and_none_for_invalid_id() {
    let interner = StringInterner::new();
    let id = interner.intern("alpha").unwrap();

    let len = interner.with_str(id, |s| s.len());
    assert_eq!(len, Some(5));

    let invalid = interner.with_str(InternedString::from_raw(999_999), |s| s.len());
    assert_eq!(invalid, None);
}

#[test]
fn test_get_all_strings_returns_id_ordered_contents() {
    let interner = StringInterner::new();
    let first = interner.intern("first").unwrap();
    let second = interner.intern("second").unwrap();
    let third = interner.intern("third").unwrap();

    assert_eq!(first.as_u32(), 0);
    assert_eq!(second.as_u32(), 1);
    assert_eq!(third.as_u32(), 2);

    let all = interner.get_all_strings();
    assert_eq!(all.len(), interner.len());
    assert_eq!(
        all,
        vec![
            "first".to_string(),
            "second".to_string(),
            "third".to_string()
        ]
    );
}
#[test]
fn test_get_all_strings_no_panic_under_concurrent_inserts() {
    let interner = Arc::new(StringInterner::with_max_capacity(200_000));

    for i in 0..128 {
        interner.intern(format!("seed_{i}")).unwrap();
    }

    let writer = {
        let interner = Arc::clone(&interner);
        std::thread::spawn(move || {
            for i in 0..20_000 {
                let _ = interner.intern(format!("writer_{i}"));
                if i % 256 == 0 {
                    std::thread::yield_now();
                }
            }
        })
    };

    for _ in 0..10_000 {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = interner.get_all_strings();
        }));
        assert!(
            result.is_ok(),
            "get_all_strings panicked under concurrent inserts"
        );
    }

    writer.join().unwrap();
}

#[test]
fn test_intern_rollback_on_capacity_exceeded() {
    // Capacity 1
    let interner = StringInterner::with_max_capacity(1);

    // 1. Intern "A" -> ID 0
    let id_a = interner.intern("A").unwrap();
    assert_eq!(id_a.as_u32(), 0);

    // 2. Intern "B" -> Fail (CapacityExceeded)
    let res = interner.intern("B");
    assert!(res.is_err());

    // 3. Intern "C" via unchecked (should get ID 1 if rollback worked, ID 2 if not)
    let id_c = interner.intern_unchecked("C");

    // Verify ID of C
    assert_eq!(
        id_c.as_u32(),
        1,
        "ID sequence should be continuous, failed attempt should rollback next_id"
    );

    // Verify get_all_strings has no gaps
    let all = interner.get_all_strings();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0], "A");
    assert_eq!(all[1], "C");
}
