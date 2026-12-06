use super::*;
use crate::observability::TelemetryConfig;
use std::sync::Arc;

#[test]
fn metrics_rs_recorder_is_send_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<MetricsRsRecorder>();
}

#[test]
fn metrics_rs_recorder_can_be_arc_boxed() {
    let _: Arc<dyn MetricsRecorder> = Arc::new(MetricsRsRecorder);
}

#[test]
fn methods_do_not_panic_without_global_recorder() {
    let recorder = MetricsRsRecorder;
    recorder.record_error(ErrorCategory::Storage);
    recorder.record_write_conflict();
    recorder.record_critical_event(CriticalEvent::LockPoison);
    recorder.record_transaction_commit(0.001, 2, "Synchronous", "committed");
}

#[test]
fn telemetry_builder_accepts_metrics_rs_recorder() {
    let telemetry = TelemetryConfig::builder()
        .metrics(Arc::new(MetricsRsRecorder))
        .build();

    telemetry.metrics.record_error(ErrorCategory::Query);
}
