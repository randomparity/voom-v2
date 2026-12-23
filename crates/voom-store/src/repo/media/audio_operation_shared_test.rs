use sqlx::sqlite::SqlitePoolOptions;
use voom_core::VoomError;

use super::*;

fn row_err(error: sqlx::Error) -> VoomError {
    map_row_err("test_table", error)
}

async fn row(sql: &str) -> SqliteRow {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::query(sql).fetch_one(&pool).await.unwrap()
}

#[test]
fn attempt_status_round_trips_every_stored_value() {
    for status in [
        AudioDispatchAttemptStatus::Active,
        AudioDispatchAttemptStatus::Terminal,
        AudioDispatchAttemptStatus::Quarantined,
        AudioDispatchAttemptStatus::Quiesced,
    ] {
        let parsed = AudioDispatchAttemptStatus::parse("t.status", status.as_str()).unwrap();
        assert_eq!(parsed, status);
    }
}

#[test]
fn attempt_status_rejects_unknown_value_naming_the_label() {
    let error =
        AudioDispatchAttemptStatus::parse("audio_x_dispatch_attempts.status", "bogus").unwrap_err();
    assert!(matches!(error, VoomError::Database { .. }), "{error:?}");
    assert!(
        error
            .to_string()
            .contains("audio_x_dispatch_attempts.status \"bogus\" not in vocab"),
        "{error}"
    );
}

#[tokio::test]
async fn row_u64_reads_non_negative_and_rejects_negative_as_database_error() {
    let row = row("SELECT 7 AS good, -1 AS bad").await;
    assert_eq!(row_u64(&row, "good", "t.good", row_err).unwrap(), 7);
    let error = row_u64(&row, "bad", "t.bad", row_err).unwrap_err();
    assert!(matches!(error, VoomError::Database { .. }), "{error:?}");
}

#[tokio::test]
async fn row_u32_and_optional_row_u64_handle_null_and_range() {
    let row = row("SELECT 5 AS small, 4294967296 AS big, NULL AS missing, -3 AS neg").await;
    assert_eq!(row_u32(&row, "small", row_err).unwrap(), 5);
    assert!(row_u32(&row, "big", row_err).is_err());
    assert_eq!(
        optional_row_u64(&row, "missing", "t.m", row_err).unwrap(),
        None
    );
    assert_eq!(
        optional_row_u64(&row, "small", "t.s", row_err).unwrap(),
        Some(5)
    );
    assert!(optional_row_u64(&row, "neg", "t.n", row_err).is_err());
}

#[test]
fn lease_id_param_rejects_values_beyond_i64() {
    assert_eq!(lease_id_param(LeaseId(9)).unwrap(), 9);
    assert!(lease_id_param(LeaseId(u64::MAX)).is_err());
}
