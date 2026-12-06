use super::*;

#[test]
#[should_panic(expected = "Transaction ID overflow")]
fn test_tx_id_overflow_panic() {
    let generator = TxIdGenerator::new();
    // Force counter to max to simulate exhaustion
    generator.set_counter(u64::MAX);
    // This should panic to prevent wrapping to 0
    let _ = generator.next();
}
