use super::*;

use voom_core::FailureClass;

use crate::test_support::fresh_initialized_pool_at;

async fn pool() -> (sqlx::SqlitePool, voom_test_support::TempDatabase) {
    let tmp = voom_test_support::TempDatabase::new().unwrap();
    let pool = fresh_initialized_pool_at(tmp.path()).await.unwrap();
    (pool, tmp)
}

fn draft(dedupe_key: &str, status: PolicyIssueStatus) -> PolicyIssueDraft {
    PolicyIssueDraft {
        dedupe_key: dedupe_key.to_owned(),
        status,
        title: "Policy compliance: container for synthetic:movie-a".to_owned(),
        body: "Policy version 2 requires {\"container\":\"mkv\"}; observed {\"container\":\"mp4\"}; status planned.".to_owned(),
        priority_reason: "policy compliance report report_1".to_owned(),
    }
}

#[tokio::test]
async fn issue_dedupe_key_column_is_nullable_and_unique_when_present() {
    let (pool, _tmp) = pool().await;

    let nullable: i64 = sqlx::query_scalar(
        "SELECT [notnull] FROM pragma_table_info('issues') WHERE name = 'dedupe_key'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(nullable, 0, "dedupe_key must be nullable");

    sqlx::query(
        "INSERT INTO issues \
         (kind, severity, priority, priority_source, status, title, body, created_at, updated_at) \
         VALUES ('policy_noncompliant', 'medium', 'normal', 'policy', 'open', 'a', 'a', ?, ?)",
    )
    .bind("1970-01-01T00:00:00Z")
    .bind("1970-01-01T00:00:00Z")
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO issues \
         (kind, severity, priority, priority_source, status, title, body, created_at, updated_at) \
         VALUES ('policy_noncompliant', 'medium', 'normal', 'policy', 'open', 'b', 'b', ?, ?)",
    )
    .bind("1970-01-01T00:00:00Z")
    .bind("1970-01-01T00:00:00Z")
    .execute(&pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO issues \
         (kind, severity, priority, priority_source, status, title, body, created_at, updated_at, dedupe_key) \
         VALUES ('policy_noncompliant', 'medium', 'normal', 'policy', 'open', 'c', 'c', ?, ?, 'same')",
    )
    .bind("1970-01-01T00:00:00Z")
    .bind("1970-01-01T00:00:00Z")
    .execute(&pool)
    .await
    .unwrap();
    let err = sqlx::query(
        "INSERT INTO issues \
         (kind, severity, priority, priority_source, status, title, body, created_at, updated_at, dedupe_key) \
         VALUES ('policy_noncompliant', 'medium', 'normal', 'policy', 'open', 'd', 'd', ?, ?, 'same')",
    )
    .bind("1970-01-01T00:00:00Z")
    .bind("1970-01-01T00:00:00Z")
    .execute(&pool)
    .await
    .unwrap_err();
    assert!(err.to_string().contains("UNIQUE"));
}

fn terminal_draft(
    ticket_id: u64,
    lease_id: Option<u64>,
    class: FailureClass,
) -> TerminalFailureIssueDraft {
    TerminalFailureIssueDraft {
        ticket_id: TicketId(ticket_id),
        lease_id: lease_id.map(LeaseId),
        severity: class.issue_severity(),
        priority: class.issue_priority(),
        priority_reason: format!("terminal failure classified {class:?}"),
        title: format!("Terminal failure on ticket {ticket_id}"),
        body: "worker timed out with no retries remaining".to_owned(),
    }
}

async fn issue_scalar<T>(pool: &sqlx::SqlitePool, sql: &str) -> T
where
    T: for<'r> sqlx::Decode<'r, sqlx::Sqlite> + sqlx::Type<sqlx::Sqlite> + Send + Unpin,
{
    sqlx::query_scalar::<_, T>(sql)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn open_terminal_failure_inserts_issue_and_ticket_lease_links() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteIssueRepo::new(pool.clone().into());
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();

    let id = repo
        .open_terminal_failure_in_tx(
            &mut tx,
            terminal_draft(7, Some(42), FailureClass::MalformedWorkerResult),
            time::OffsetDateTime::UNIX_EPOCH,
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let kind: String = issue_scalar(
        &pool,
        &format!("SELECT kind FROM issues WHERE id = {}", id.0),
    )
    .await;
    assert_eq!(kind, "terminal_failure");
    let severity: String = issue_scalar(
        &pool,
        &format!("SELECT severity FROM issues WHERE id = {}", id.0),
    )
    .await;
    assert_eq!(severity, "high", "non-retriable class stamps high severity");
    let priority: String = issue_scalar(
        &pool,
        &format!("SELECT priority FROM issues WHERE id = {}", id.0),
    )
    .await;
    assert_eq!(priority, "high");
    let source: String = issue_scalar(
        &pool,
        &format!("SELECT priority_source FROM issues WHERE id = {}", id.0),
    )
    .await;
    assert_eq!(source, "system", "auto-opened issues are system priority");
    let status: String = issue_scalar(
        &pool,
        &format!("SELECT status FROM issues WHERE id = {}", id.0),
    )
    .await;
    assert_eq!(status, "open");
    let dedupe: String = issue_scalar(
        &pool,
        &format!("SELECT dedupe_key FROM issues WHERE id = {}", id.0),
    )
    .await;
    assert_eq!(dedupe, "terminal_failure:ticket:7");

    let links: Vec<(String, String, i64)> =
        sqlx::query_as("SELECT link_type, target_type, target_id FROM issue_links WHERE issue_id = ? ORDER BY link_type")
            .bind(i64::try_from(id.0).unwrap())
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        links,
        vec![
            ("lease".to_owned(), "lease".to_owned(), 42),
            ("ticket".to_owned(), "ticket".to_owned(), 7),
        ]
    );
}

#[tokio::test]
async fn open_terminal_failure_without_lease_links_only_ticket() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteIssueRepo::new(pool.clone().into());
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();

    let id = repo
        .open_terminal_failure_in_tx(
            &mut tx,
            terminal_draft(9, None, FailureClass::WorkerTimeout),
            time::OffsetDateTime::UNIX_EPOCH,
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();

    // Retriable-exhausted class stamps medium severity / normal priority.
    let severity: String = issue_scalar(
        &pool,
        &format!("SELECT severity FROM issues WHERE id = {}", id.0),
    )
    .await;
    assert_eq!(severity, "medium");
    let priority: String = issue_scalar(
        &pool,
        &format!("SELECT priority FROM issues WHERE id = {}", id.0),
    )
    .await;
    assert_eq!(priority, "normal");

    let link_count: i64 = issue_scalar(
        &pool,
        &format!("SELECT COUNT(*) FROM issue_links WHERE issue_id = {}", id.0),
    )
    .await;
    assert_eq!(link_count, 1, "no lease => only the ticket link");
}

#[tokio::test]
async fn open_terminal_failure_is_idempotent_per_ticket() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteIssueRepo::new(pool.clone().into());
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();

    let first = repo
        .open_terminal_failure_in_tx(
            &mut tx,
            terminal_draft(3, Some(1), FailureClass::ApprovalRequired),
            time::OffsetDateTime::UNIX_EPOCH,
        )
        .await
        .unwrap();
    let second = repo
        .open_terminal_failure_in_tx(
            &mut tx,
            terminal_draft(3, Some(1), FailureClass::ApprovalRequired),
            time::OffsetDateTime::UNIX_EPOCH,
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();

    assert_eq!(first, second, "same ticket returns the same issue id");
    let issue_count: i64 = issue_scalar(
        &pool,
        "SELECT COUNT(*) FROM issues WHERE kind = 'terminal_failure'",
    )
    .await;
    assert_eq!(issue_count, 1, "exactly one issue per terminal transition");
    let link_count: i64 = issue_scalar(
        &pool,
        &format!(
            "SELECT COUNT(*) FROM issue_links WHERE issue_id = {}",
            first.0
        ),
    )
    .await;
    assert_eq!(
        link_count, 2,
        "links are not duplicated on the idempotent path"
    );
}

#[tokio::test]
async fn upsert_policy_issue_creates_then_updates_same_dedupe_key() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteIssueRepo::new(pool.clone().into());
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();

    let created = repo
        .upsert_policy_noncompliant_in_tx(
            &mut tx,
            draft(
                "policy_noncompliant:v1:policy_document_id=1:input_set_id=2:check=a",
                PolicyIssueStatus::Planned,
            ),
            time::OffsetDateTime::UNIX_EPOCH,
        )
        .await
        .unwrap();
    assert_eq!(created.kind, PolicyIssueMutationKind::Created);
    assert_eq!(created.row.status, PolicyIssueStatus::Planned);

    let mut changed = draft(
        "policy_noncompliant:v1:policy_document_id=1:input_set_id=2:check=a",
        PolicyIssueStatus::Open,
    );
    changed.title = "Policy compliance: blocked container for synthetic:movie-a".to_owned();
    let updated = repo
        .upsert_policy_noncompliant_in_tx(&mut tx, changed, time::OffsetDateTime::UNIX_EPOCH)
        .await
        .unwrap();
    assert_eq!(updated.kind, PolicyIssueMutationKind::Updated);
    assert_eq!(updated.row.id, created.row.id);
    assert_eq!(updated.row.status, PolicyIssueStatus::Open);
    assert_eq!(updated.row.epoch, created.row.epoch + 1);

    tx.commit().await.unwrap();
}

#[tokio::test]
async fn resolve_matching_policy_issue_resolves_only_exact_dedupe_key() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteIssueRepo::new(pool.clone().into());
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let matching_key = "policy_noncompliant:v1:policy_document_id=1:input_set_id=2:check=matching";
    let other_key = "policy_noncompliant:v1:policy_document_id=1:input_set_id=2:check=other";
    let matching = repo
        .upsert_policy_noncompliant_in_tx(
            &mut tx,
            draft(matching_key, PolicyIssueStatus::Planned),
            time::OffsetDateTime::UNIX_EPOCH,
        )
        .await
        .unwrap();
    let other = repo
        .upsert_policy_noncompliant_in_tx(
            &mut tx,
            draft(other_key, PolicyIssueStatus::Planned),
            time::OffsetDateTime::UNIX_EPOCH,
        )
        .await
        .unwrap();

    let resolved = repo
        .resolve_policy_noncompliant_by_dedupe_key_in_tx(
            &mut tx,
            matching_key,
            "Policy compliance resolved: container for synthetic:movie-a",
            "Current report marks this check compliant.",
            time::OffsetDateTime::UNIX_EPOCH,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resolved.kind, PolicyIssueMutationKind::Resolved);
    assert_eq!(resolved.row.id, matching.row.id);
    assert_eq!(resolved.row.status, PolicyIssueStatus::Resolved);

    let live = repo
        .list_live_policy_noncompliant_by_dedupe_prefix_in_tx(
            &mut tx,
            "policy_noncompliant:v1:policy_document_id=1:input_set_id=2:%",
        )
        .await
        .unwrap();
    assert_eq!(live, vec![other.row]);
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn list_open_policy_issues_by_document_and_input_prefix_for_no_longer_emitted_resolution() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteIssueRepo::new(pool.clone().into());
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let prefix = "policy_noncompliant:v1:policy_document_id=1:input_set_id=2:%";
    let matching = repo
        .upsert_policy_noncompliant_in_tx(
            &mut tx,
            draft(
                "policy_noncompliant:v1:policy_document_id=1:input_set_id=2:check=a",
                PolicyIssueStatus::Planned,
            ),
            time::OffsetDateTime::UNIX_EPOCH,
        )
        .await
        .unwrap();
    let _different_input = repo
        .upsert_policy_noncompliant_in_tx(
            &mut tx,
            draft(
                "policy_noncompliant:v1:policy_document_id=1:input_set_id=3:check=b",
                PolicyIssueStatus::Planned,
            ),
            time::OffsetDateTime::UNIX_EPOCH,
        )
        .await
        .unwrap();
    let resolved_key = "policy_noncompliant:v1:policy_document_id=1:input_set_id=2:check=resolved";
    repo.upsert_policy_noncompliant_in_tx(
        &mut tx,
        draft(resolved_key, PolicyIssueStatus::Planned),
        time::OffsetDateTime::UNIX_EPOCH,
    )
    .await
    .unwrap();
    repo.resolve_policy_noncompliant_by_dedupe_key_in_tx(
        &mut tx,
        resolved_key,
        "resolved",
        "resolved",
        time::OffsetDateTime::UNIX_EPOCH,
    )
    .await
    .unwrap();

    let live = repo
        .list_live_policy_noncompliant_by_dedupe_prefix_in_tx(&mut tx, prefix)
        .await
        .unwrap();
    assert_eq!(live, vec![matching.row]);
    tx.commit().await.unwrap();
}

async fn provenance(
    pool: &sqlx::SqlitePool,
    ticket: u64,
) -> Result<Option<TerminalFailureProvenance>, VoomError> {
    let repo = SqliteIssueRepo::new(pool.clone().into());
    let mut tx = crate::test_support::begin_test_tx(pool).await.unwrap();
    let out = repo
        .terminal_failure_provenance_in_tx(&mut tx, TicketId(ticket))
        .await;
    tx.rollback().await.unwrap();
    out
}

async fn open_terminal(pool: &sqlx::SqlitePool, ticket: u64, lease: Option<u64>) -> IssueId {
    let repo = SqliteIssueRepo::new(pool.clone().into());
    let mut tx = crate::test_support::begin_test_tx(pool).await.unwrap();
    let id = repo
        .open_terminal_failure_in_tx(
            &mut tx,
            terminal_draft(ticket, lease, FailureClass::MalformedTicketPayload),
            time::OffsetDateTime::UNIX_EPOCH,
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();
    id
}

async fn add_link(pool: &sqlx::SqlitePool, issue: IssueId, link_type: &str, target: i64) {
    sqlx::query(
        "INSERT INTO issue_links (issue_id, link_type, target_type, target_id, created_at) \
         VALUES (?, ?, ?, ?, '1970-01-01T00:00:00Z')",
    )
    .bind(i64::try_from(issue.0).unwrap())
    .bind(link_type)
    .bind(link_type)
    .bind(target)
    .execute(pool)
    .await
    .unwrap();
}

/// The provenance read is what lets a caller prove a terminal failure was
/// lease-free (#956): it reports the issue and its lease link, if any.
#[tokio::test]
async fn terminal_failure_provenance_reports_ticket_only_and_leased_issues() {
    let (pool, _tmp) = pool().await;
    assert_eq!(provenance(&pool, 7).await.unwrap(), None);

    let lease_free = open_terminal(&pool, 7, None).await;
    let leased = open_terminal(&pool, 8, Some(42)).await;

    assert_eq!(
        provenance(&pool, 7).await.unwrap(),
        Some(TerminalFailureProvenance {
            issue_id: lease_free,
            lease_id: None,
        })
    );
    assert_eq!(
        provenance(&pool, 8).await.unwrap(),
        Some(TerminalFailureProvenance {
            issue_id: leased,
            lease_id: Some(LeaseId(42)),
        })
    );
}

/// Links that no terminal-failure writer produces are corrupt storage, not a
/// different answer: each must surface as a database error.
#[tokio::test]
async fn terminal_failure_provenance_rejects_contradictory_links() {
    for (link_type, target) in [("ticket", 99), ("ticket", 7), ("worker", 3), ("lease", 43)] {
        let (pool, _tmp) = pool().await;
        let issue = open_terminal(&pool, 7, Some(42)).await;
        add_link(&pool, issue, link_type, target).await;

        let err = provenance(&pool, 7).await.unwrap_err();

        assert!(
            matches!(err, VoomError::Database { .. }),
            "{link_type} {target}: {err:?}"
        );
    }
}

#[tokio::test]
async fn a_low_quality_issue_is_opened_once_for_a_file_and_can_open_again() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteIssueRepo::new(pool.clone().into());
    let now = OffsetDateTime::UNIX_EPOCH;
    let mut draft = LowQualityIssueDraft {
        file_version_id: FileVersionId(4),
        file_asset_id: FileAssetId(2),
        priority_reason: "a limit is missed".to_owned(),
        title: "first".to_owned(),
        body: "b".to_owned(),
    };
    let mut tx = crate::tx::begin_read_then_write(&pool.clone().into(), "test")
        .await
        .unwrap();
    let id = repo
        .open_low_quality_in_tx(&mut tx, &draft, now)
        .await
        .unwrap();
    for version in [3, 4] {
        repo.resolve_low_quality_in_tx(&mut tx, FileVersionId(version), now)
            .await
            .unwrap();
    }
    let status = "SELECT status || ' ' || title || ' ' || epoch FROM issues";
    let found: Vec<String> = sqlx::query_scalar(status)
        .fetch_all(tx.raw_conn())
        .await
        .unwrap();
    assert_eq!(found, ["resolved first 1"]);

    draft.title = "second".to_owned();
    let again = repo.open_low_quality_in_tx(&mut tx, &draft, now).await;

    assert_eq!(again.unwrap(), id);
    let found: Vec<String> = sqlx::query_scalar(status)
        .fetch_all(tx.raw_conn())
        .await
        .unwrap();
    assert_eq!(found, ["open second 2"]);
    let links: Vec<(String, i64)> = sqlx::query_as("SELECT link_type, target_id FROM issue_links")
        .fetch_all(tx.raw_conn())
        .await
        .unwrap();
    assert_eq!(links, [("file_asset".to_owned(), 2)]);
}
