use super::*;
use std::time::Duration;

#[tokio::test(start_paused = true)]
async fn notify_before_wait_is_not_lost() {
    let wake = PublicationWake::new();
    let mut rx = wake.subscribe();
    wake.notify();
    assert_eq!(
        next_check(&mut rx, Duration::from_hours(1)).await,
        WakeReason::Notified
    );
}

#[tokio::test(start_paused = true)]
async fn missed_notify_resolves_by_fallback() {
    let wake = PublicationWake::new();
    let mut rx = wake.subscribe();
    assert_eq!(
        next_check(&mut rx, FALLBACK_POLL).await,
        WakeReason::Fallback
    );
}

#[tokio::test(start_paused = true)]
async fn one_notify_wakes_one_check_then_rearms() {
    let wake = PublicationWake::new();
    let mut rx = wake.subscribe();
    wake.notify();
    assert_eq!(
        next_check(&mut rx, FALLBACK_POLL).await,
        WakeReason::Notified
    );
    assert_eq!(
        next_check(&mut rx, FALLBACK_POLL).await,
        WakeReason::Fallback
    );
}
