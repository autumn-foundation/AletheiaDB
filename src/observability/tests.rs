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
