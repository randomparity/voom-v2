use super::*;

#[test]
fn every_failure_class_maps_to_its_error_code() {
    for &class in FailureClass::ALL {
        let error = voom_error_for_failure_class(class, "worker said no".to_owned());
        assert_eq!(error.error_code(), class.into_error_code(), "{class:?}");
        assert!(
            error.to_string().ends_with("worker said no"),
            "{class:?}: {error}"
        );
    }
}

#[test]
fn a_worker_that_never_answers_timed_out_and_did_not_crash() {
    let error = super::map_protocol_error(&voom_worker_protocol::ProtocolError::Timeout {
        elapsed: std::time::Duration::from_secs(30),
        detail: "dispatch: worker did not send a response line".to_owned(),
    });
    assert!(
        matches!(error, voom_core::VoomError::WorkerTimeout(_)),
        "{error}"
    );
}
