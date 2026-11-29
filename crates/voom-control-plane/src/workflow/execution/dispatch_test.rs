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
