use super::*;

#[test]
fn default_telemetry_is_noop() {
    let telemetry = TelemetryConfig::default();
    assert_eq!(&*telemetry.service_name, DB_SYSTEM_NAME);
    telemetry.metrics.record_error(ErrorCategory::Other);
}

#[test]
fn install_accepts_replacement_config() {
    install(TelemetryConfig::default());
    install(
        TelemetryConfig::builder()
            .service_name("test-service")
            .build(),
    );
    record_error(ErrorCategory::Query);
}

#[test]
fn an_error_count_ignores_other_threads() {
    let before = METRICS.snapshot().error_transaction_total;
    let errors = errors_recorded_by(|| {
        record_error(ErrorCategory::Transaction);
        std::thread::spawn(|| record_error(ErrorCategory::Transaction))
            .join()
            .expect("the other thread records its error");
    });
    assert_eq!(errors, [ErrorCategory::Transaction]);
    // The process-wide count holds both errors, and those of other tests.
    assert!(METRICS.snapshot().error_transaction_total >= before + 2);
}
