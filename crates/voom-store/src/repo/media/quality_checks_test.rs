use serde_json::json;

use super::*;

const ORIGINAL: FileVersionId = FileVersionId(1);
const NOW: OffsetDateTime = OffsetDateTime::UNIX_EPOCH;

struct Checks {
    repo: SqliteQualityCheckRepo,
    pool: StorePool,
    _tmp: voom_test_support::TempDatabase,
}

impl Checks {
    /// Has the file versions 1 to 3, and the ready tickets 1 to 3.
    async fn new() -> Self {
        let tmp = voom_test_support::TempDatabase::new().unwrap();
        let raw = crate::test_support::fresh_initialized_pool_at(tmp.path())
            .await
            .unwrap();
        crate::test_support::seed_synthetic_rooted_locations(&raw, 1, 3)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO tickets (id, kind, state, priority, payload, max_attempts, \
                 next_eligible_at, created_at, state_changed_at) \
             SELECT value, 'k', 'ready', 0, '{}', 1, '1970-01-01T00:00:00Z', \
                 '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z' FROM json_each('[1, 2, 3]')",
        )
        .execute(&raw)
        .await
        .unwrap();
        let pool: StorePool = raw.into();
        Self {
            repo: SqliteQualityCheckRepo::new(pool.clone()),
            pool,
            _tmp: tmp,
        }
    }

    async fn tx(&self) -> StoreTx<'static> {
        crate::tx::begin_read_then_write(&self.pool, "test")
            .await
            .unwrap()
    }

    async fn check(&self, tx: &mut StoreTx<'_>, version: u64, scorers: &[(&str, u64)]) -> u64 {
        let version = FileVersionId(version);
        let check = self
            .repo
            .create_in_tx(tx, version, ORIGINAL, NOW)
            .await
            .unwrap();
        for (scorer, ticket) in scorers {
            self.repo
                .add_scorer_in_tx(tx, check, scorer, TicketId(*ticket))
                .await
                .unwrap();
        }
        check
    }
}

fn scores(version: &str) -> ScoresRecord {
    ScoresRecord {
        version: version.to_owned(),
        measures: json!([{"name": "average", "value": 9450}]),
        scenes: json!([{"start_ms": 4000}]),
        scored_at: NOW + Duration::HOUR,
    }
}

#[tokio::test]
async fn scores_are_stored_once_for_the_scorer_that_waits_for_them() {
    let checks = Checks::new().await;
    let mut tx = checks.tx().await;
    let id = checks
        .check(&mut tx, 2, &[("vmaf", 1), ("banding", 1)])
        .await;

    let stored = scores("v1");
    checks
        .repo
        .record_scores_in_tx(&mut tx, TicketId(1), "vmaf", &stored)
        .await
        .unwrap();

    let found = checks.repo.get_in_tx(&mut tx, id).await.unwrap().unwrap();
    let scorer = |name: &str, scores| CheckScorerRecord {
        scorer: name.to_owned(),
        ticket_id: TicketId(1),
        scores,
        failed: None,
    };
    let expected = QualityCheckRecord {
        id,
        file_version_id: FileVersionId(2),
        original_version_id: ORIGINAL,
        requested_at: NOW,
        scorers: vec![scorer("banding", None), scorer("vmaf", Some(stored))],
    };
    assert_eq!(found, expected);
    assert_eq!(checks.repo.get_in_tx(&mut tx, 99).await.unwrap(), None);

    for (ticket, scorer) in [(1, "vmaf"), (1, "xpsnr"), (2, "banding")] {
        let again = checks
            .repo
            .record_scores_in_tx(&mut tx, TicketId(ticket), scorer, &scores("v2"))
            .await
            .unwrap_err();
        assert!(matches!(again, VoomError::Conflict(_)), "{again}");
    }
    let unchanged = checks.repo.get_in_tx(&mut tx, id).await.unwrap().unwrap();
    assert_eq!(unchanged, expected);
}

#[tokio::test]
async fn a_scorer_that_failed_keeps_its_reason() {
    let checks = Checks::new().await;
    let mut tx = checks.tx().await;
    let id = checks.check(&mut tx, 2, &[("vmaf", 1)]).await;
    let ticket = TicketId(1);
    let repo = &checks.repo;
    repo.record_failure_in_tx(&mut tx, ticket, "vmaf", "too small")
        .await
        .unwrap();

    let again = repo
        .record_failure_in_tx(&mut tx, ticket, "vmaf", "x")
        .await;
    assert!(matches!(again, Err(VoomError::Conflict(_))), "{again:?}");
    let scores = scores("v1");
    let late = repo.record_scores_in_tx(&mut tx, ticket, "vmaf", &scores);
    let late = late.await;
    assert!(matches!(late, Err(VoomError::Conflict(_))), "{late:?}");
    let found = repo.get_in_tx(&mut tx, id).await.unwrap().unwrap();
    assert_eq!(found.scorers[0].failed.as_deref(), Some("too small"));
    assert_eq!(found.scorers[0].scores, None);
}

#[tokio::test]
async fn the_newest_check_of_each_version_in_use_is_listed() {
    let checks = Checks::new().await;
    let mut tx = checks.tx().await;
    checks.check(&mut tx, 2, &[("vmaf", 1)]).await;
    let other = checks.check(&mut tx, 3, &[("vmaf", 2)]).await;
    let newest = checks.check(&mut tx, 2, &[("banding", 3)]).await;
    let listed = async |tx: &mut StoreTx<'_>, version: Option<u64>| {
        let version = version.map(FileVersionId);
        let found = checks.repo.newest_in_tx(tx, version).await.unwrap();
        found.iter().map(|check| check.id).collect::<Vec<_>>()
    };

    assert_eq!(listed(&mut tx, None).await, [other, newest]);
    assert_eq!(listed(&mut tx, Some(2)).await, [newest]);
    assert!(listed(&mut tx, Some(1)).await.is_empty());

    sqlx::query("UPDATE file_versions SET retired_at = '1970-01-01T00:00:00Z' WHERE id = 2")
        .execute(tx.raw_conn())
        .await
        .unwrap();
    assert_eq!(listed(&mut tx, None).await, [other]);
}

#[tokio::test]
async fn a_check_needs_its_original_until_it_is_done_or_was_not_started_for_a_week() {
    let checks = Checks::new().await;
    let mut tx = checks.tx().await;
    let id = checks.check(&mut tx, 2, &[("vmaf", 1)]).await;
    let day = NOW + Duration::DAY;
    let later = NOW + Duration::days(8);

    for (state, soon, late) in [
        ("pending", Some(id), None),
        ("ready", Some(id), None),
        ("leased", Some(id), Some(id)),
        ("succeeded", None, None),
        ("failed", None, None),
    ] {
        sqlx::query("UPDATE tickets SET state = ? WHERE id = 1")
            .bind(state)
            .execute(tx.raw_conn())
            .await
            .unwrap();
        for (now, waiting) in [(day, soon), (later, late)] {
            let found = checks
                .repo
                .waiting_for_original_in_tx(&mut tx, ORIGINAL, now)
                .await
                .unwrap();
            assert_eq!(found, waiting, "{state} at {now}");
        }
    }
    let other = checks
        .repo
        .waiting_for_original_in_tx(&mut tx, FileVersionId(2), day)
        .await;
    assert_eq!(other.unwrap(), None);
}
