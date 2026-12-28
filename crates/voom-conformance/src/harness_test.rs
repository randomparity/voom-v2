use super::*;

#[test]
fn suite_result_merges_passes_and_failures() {
    let mut a = SuiteResult::default();
    a.pass("a");
    a.fail("b", "bad");
    let mut b = SuiteResult::default();
    b.pass("c");
    a.extend(b);
    assert_eq!(a.passed, vec!["a", "c"]);
    assert_eq!(a.failed, vec![("b".to_owned(), "bad".to_owned())]);
}

#[test]
fn empty_active_suite_becomes_failure() {
    let mut result = SuiteResult::default();
    result.fail_if_empty_for("echo-worker");
    assert!(!result.all_passed());
    assert_eq!(result.failed[0].0, "echo-worker::empty_suite");
}

#[test]
fn start_line_follows_the_rules_of_the_agent() {
    let line = |address: &str| format!("BOUND {{\"addr\":\"{address}\"}}\n");
    assert!(start_line(line("127.0.0.1:40123").as_bytes()).is_ok());

    for address in [
        "0.0.0.0:40123",
        "[::1]:40123",
        "192.0.2.1:40123",
        "127.0.0.1:0",
    ] {
        let problem = start_line(line(address).as_bytes()).unwrap_err();
        assert!(problem.contains("IPv4 loopback"), "{address}: {problem}");
    }
    assert!(start_line(line("127.0.0.1:40123").trim_end().as_bytes()).is_err());
    let long = line("127.0.0.1:40123").replace('\n', &format!("{}\n", " ".repeat(16 * 1024)));
    assert!(start_line(long.as_bytes()).unwrap_err().contains("bytes"));
}
