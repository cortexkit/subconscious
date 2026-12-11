use super::*;

#[test]
fn a_refused_hello_logs_its_code_and_message_at_warn() {
    let hello = Frame::build(FrameType::Hello, control_flags(), 0, 0, 7, Vec::new()).unwrap();
    let refusal =
        control_error_frame(&hello, "invalid_hello", "capability name is not valid").unwrap();
    let accepted = Frame::build(FrameType::HelloAck, control_flags(), 0, 0, 7, Vec::new()).unwrap();

    let logs = crate::test_logs::capture("subc_daemon::control", || {
        log_hello_refusals(Some("colliculus"), 42, std::slice::from_ref(&refusal));
        log_hello_refusals(Some("colliculus"), 43, std::slice::from_ref(&accepted));
    });

    assert_eq!(logs.len(), 1, "only the refusal is logged: {logs:?}");
    let (level, fields) = &logs[0];
    assert_eq!(*level, tracing::Level::WARN);
    assert_eq!(fields["message"], "module HELLO refused");
    assert_eq!(fields["module_id"], "colliculus");
    assert_eq!(fields["connection_id"], "42");
    assert_eq!(fields["code"], "invalid_hello");
    assert_eq!(fields["reason"], "capability name is not valid");
}
