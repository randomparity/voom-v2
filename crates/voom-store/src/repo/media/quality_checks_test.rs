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
        self.check_with_limits(tx, version, scorers, None).await
    }

    async fn check_with_limits(
        &self,
        tx: &mut StoreTx<'_>,
        version: u64,
        scorers: &[(&str, u64)],
        limits: Option<CheckLimits>,
    ) -> u64 {
        let new = NewQualityCheck {
            file_version: FileVersionId(version),
            original_version: ORIGINAL,
            job: limits.as_ref().map(|_| JobId(4)),
            limits,
            failed: None,
        };
        let check = self.repo.create_in_tx(tx, &new, NOW).await.unwrap();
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
        verdict: None,
    };
    let expected = QualityCheckRecord {
        id,
        file_version_id: FileVersionId(2),
        original_version_id: ORIGINAL,
        job_id: None,
        limits: None,
        requested_at: NOW,
        failed: None,
        verdict: None,
        decision: None,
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
        let found = checks.repo.newest_in_tx(tx, version, false).await.unwrap();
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
async fn all_checks_of_a_version_are_listed_newest_first() {
    let checks = Checks::new().await;
    let mut tx = checks.tx().await;
    let first = checks.check(&mut tx, 2, &[("vmaf", 1)]).await;
    checks.check(&mut tx, 3, &[("vmaf", 2)]).await;
    let second = checks.check(&mut tx, 2, &[("vmaf", 1), ("xpsnr", 2)]).await;

    let found = checks
        .repo
        .of_version_in_tx(&mut tx, FileVersionId(2))
        .await
        .unwrap();

    let ids: Vec<_> = found.iter().map(|check| check.id).collect();
    assert_eq!(ids, [second, first]);
    assert_eq!(found[0].scorers.len(), 2);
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

fn limits() -> CheckLimits {
    CheckLimits {
        require: vec!["vmaf.average >= 93.5".parse().unwrap()],
        needs_review: true,
    }
}

#[tokio::test]
async fn a_check_keeps_its_limits_and_verdicts() {
    let checks = Checks::new().await;
    let mut tx = checks.tx().await;
    let scorers = [("vmaf", 1), ("banding", 2)];
    let id = checks
        .check_with_limits(&mut tx, 2, &scorers, Some(limits()))
        .await;
    let other = checks.check(&mut tx, 3, &[("vmaf", 3)]).await;
    let repo = &checks.repo;

    let verdicts = [("vmaf", QualityVerdict::Low)];
    repo.record_verdict_in_tx(&mut tx, id, QualityVerdict::Low, &verdicts)
        .await
        .unwrap();

    let found = repo.of_ticket_in_tx(&mut tx, TicketId(2)).await.unwrap();
    let found = found.unwrap();
    assert_eq!((found.id, found.job_id), (id, Some(JobId(4))));
    assert_eq!(found.limits, Some(limits()));
    assert_eq!(found.verdict, Some(QualityVerdict::Low));
    let scorers: Vec<_> = found.scorers.iter().map(|s| s.verdict).collect();
    assert_eq!(scorers, [None, Some(QualityVerdict::Low)]);
    let other = repo.get_in_tx(&mut tx, other).await.unwrap().unwrap();
    assert_eq!((other.verdict, other.scorers[0].verdict), (None, None));
    let none = repo.of_ticket_in_tx(&mut tx, TicketId(9)).await.unwrap();
    assert_eq!(none, None);
}

#[tokio::test]
async fn the_newest_check_with_limits_is_found_behind_one_without() {
    let checks = Checks::new().await;
    let mut tx = checks.tx().await;
    let id = checks
        .check_with_limits(&mut tx, 2, &[("vmaf", 1)], Some(limits()))
        .await;
    checks.check(&mut tx, 2, &[("vmaf", 2)]).await;

    for (version, expected) in [(2, Some(id)), (3, None)] {
        let found = checks
            .repo
            .newest_with_limits_in_tx(&mut tx, FileVersionId(version), false)
            .await
            .unwrap();
        assert_eq!(found.map(|check| check.id), expected);
    }
}

#[tokio::test]
async fn the_newest_decision_about_a_check_counts() {
    let checks = Checks::new().await;
    let mut tx = checks.tx().await;
    let id = checks.check(&mut tx, 2, &[("vmaf", 1)]).await;
    let later = NOW + Duration::DAY;
    for (accepted, decided_at) in [(true, NOW), (false, later)] {
        let decision = QualityDecision {
            accepted,
            decided_at,
        };
        checks
            .repo
            .decide_in_tx(&mut tx, id, decision)
            .await
            .unwrap();
        let found = checks.repo.get_in_tx(&mut tx, id).await.unwrap().unwrap();
        assert_eq!(found.decision, Some(decision));
    }
    tx.commit().await.unwrap();

    let rejected = checks.repo.list_rejected(&[ORIGINAL]).await.unwrap();
    let expected = RejectedConversion {
        original_version_id: ORIGINAL,
        decided_at: later,
    };
    assert_eq!(rejected, [expected]);
    let other = checks.repo.list_rejected(&[FileVersionId(2)]).await;
    assert!(other.unwrap().is_empty());
}
