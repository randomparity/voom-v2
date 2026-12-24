use serde_json::json;

use super::*;

const T0: OffsetDateTime = OffsetDateTime::UNIX_EPOCH;

async fn pool() -> (StorePool, voom_test_support::TempDatabase) {
    let tmp = voom_test_support::TempDatabase::new().unwrap();
    let pool = crate::test_support::fresh_initialized_pool_at(tmp.path())
        .await
        .unwrap();
    (pool.into(), tmp)
}

fn subject(phase_ordinal: u32) -> DecisionSubject {
    DecisionSubject {
        job_id: JobId(3),
        branch_id: "branch".to_owned(),
        phase_ordinal,
        phase_name: "video".to_owned(),
        policy_version_id: Some(PolicyVersionId(4)),
        file_version_id: FileVersionId(5),
        media_snapshot_id: MediaSnapshotId(6),
    }
}

fn ran() -> StatementDecision {
    StatementDecision {
        location: "operations[0]".to_owned(),
        kind: "transcode_video".to_owned(),
        statement: json!({"type": "transcode_video"}),
        conditions: json!([]),
        outcome: "run".to_owned(),
        reason: "codec differs".to_owned(),
        settings: Some(json!({"crf": 23})),
        node_id: Some("node".to_owned()),
    }
}

fn skipped() -> StatementDecision {
    StatementDecision {
        location: "operations[1]".to_owned(),
        conditions: json!([{"result": "not_matched"}]),
        outcome: "skipped".to_owned(),
        settings: None,
        node_id: None,
        ..ran()
    }
}

#[tokio::test]
async fn decisions_are_listed_by_phase_and_statement_and_the_first_one_stays() {
    let (pool, _tmp) = pool().await;
    let repo = SqlitePolicyDecisionRepo::new(pool.clone());
    let mut tx = crate::tx::begin_read_then_write(&pool, "test")
        .await
        .unwrap();
    repo.record_in_tx(&mut tx, &subject(1), &[ran()], T0)
        .await
        .unwrap();
    repo.record_in_tx(&mut tx, &subject(0), &[ran(), skipped()], T0)
        .await
        .unwrap();

    repo.record_in_tx(&mut tx, &subject(1), &[skipped()], T0)
        .await
        .unwrap();

    let listed = repo
        .list_for_branch_in_tx(&mut tx, JobId(3), "branch")
        .await
        .unwrap();
    assert_eq!(
        listed
            .iter()
            .map(|row| (row.subject.phase_ordinal, row.statement_ordinal))
            .collect::<Vec<_>>(),
        [(0, 0), (0, 1), (1, 0)]
    );
    assert_eq!(listed[1].decision, skipped());
    assert_eq!(listed[2].subject, subject(1));
    assert_eq!(listed[2].decision, ran());

    for (job, version, node, expected) in [
        (3, 5, "node", Some(0)),
        (4, 5, "node", None),
        (3, 6, "node", None),
        (3, 5, "other", None),
    ] {
        let found = repo
            .find_for_node_in_tx(&mut tx, JobId(job), FileVersionId(version), node)
            .await
            .unwrap();
        assert_eq!(
            found.map(|row| row.statement_ordinal),
            expected,
            "job {job}, version {version}, {node}"
        );
    }
}

#[tokio::test]
async fn a_skipped_statement_cannot_name_a_plan_node() {
    let (pool, _tmp) = pool().await;
    let repo = SqlitePolicyDecisionRepo::new(pool.clone());
    let mut tx = crate::tx::begin_read_then_write(&pool, "test")
        .await
        .unwrap();
    let wrong = StatementDecision {
        node_id: Some("node".to_owned()),
        ..skipped()
    };

    let result = repo.record_in_tx(&mut tx, &subject(0), &[wrong], T0).await;

    assert!(result.is_err());
}
