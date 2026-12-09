use tokio::process::Command;

use super::*;

#[test]
fn text_file_busy_is_detected_for_etxtbsy_only() {
    // ETXTBSY (os error 26) is the transient exec race we retry: another
    // thread's fork briefly inherited a writable fd to a freshly written
    // executable. ENOENT and other errors are real failures we must not retry.
    assert!(is_text_file_busy(&std::io::Error::from_raw_os_error(26)));
    assert!(!is_text_file_busy(&std::io::Error::from_raw_os_error(2)));
    assert!(!is_text_file_busy(&std::io::Error::other(
        "not an os error"
    )));
}

#[tokio::test]
async fn media_spawn_stamps_actual_caller_identity() {
    let mut command = Command::new("sh");
    command.args(["-c", "test \"$VOOM_MEDIA_CALLER_PID\" = \"$PPID\""]);
    command.env("VOOM_MEDIA_CALLER_PID", "wrong inherited identity");
    assert!(
        output_retrying_etxtbsy(&mut command)
            .await
            .unwrap()
            .status
            .success()
    );
}
