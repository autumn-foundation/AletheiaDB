use super::*;

#[test]
fn idem_key_format_is_workflow_colon_step() {
    assert_eq!(idem_key("wf-42", 7), "wf-42:7");
    assert_eq!(idem_key("a:b", 0), "a:b:0");
}

#[test]
fn workflow_status_round_trips() {
    for s in [
        WorkflowStatus::Pending,
        WorkflowStatus::Running,
        WorkflowStatus::Completed,
        WorkflowStatus::Failed,
    ] {
        assert_eq!(WorkflowStatus::from_token(s.as_str()), Some(s));
    }
    assert_eq!(WorkflowStatus::from_token("bogus"), None);
}

#[test]
fn step_status_round_trips() {
    for s in [StepStatus::Completed, StepStatus::Failed] {
        assert_eq!(StepStatus::from_token(s.as_str()), Some(s));
    }
    assert_eq!(StepStatus::from_token("pending"), None);
}
