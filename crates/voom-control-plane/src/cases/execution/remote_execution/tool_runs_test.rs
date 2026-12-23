use std::sync::Arc;

use time::OffsetDateTime;
use voom_core::{TicketId, WorkerId, clock_test_support::FrozenClock};
use voom_store::StorePool;
use voom_store::repo::execution::tool_runs::ToolRun;
use voom_test_support::commit_node::SimulatedOwnerNode;
use voom_worker_protocol::{MediaTool, ToolRunPurpose};

use super::*;

struct Fixture {
    cp: ControlPlane,
    pool: sqlx::SqlitePool,
    owner: SimulatedOwnerNode,
    _database: voom_test_support::TempDatabase,
}

/// Worker 1 holds lease 1 on a remux and lease 2 on a scan. Worker 2 belongs to no node.
async fn fixture() -> Fixture {
    let database = voom_test_support::TempDatabase::new().unwrap();
    let url = format!("sqlite://{}", database.path().display());
    voom_store::init(&url).await.unwrap();
    let pool = voom_store::connect(&url).await.unwrap();
    let clock = Arc::new(FrozenClock::new(OffsetDateTime::UNIX_EPOCH));
    let cp = ControlPlane::open_with_pool(pool.clone().into(), clock)
        .await
        .unwrap();
    voom_store::test_support::seed_test_rooted_location(&pool)
        .await
        .unwrap();
    let owner = SimulatedOwnerNode::new().unwrap();
    owner.install(&pool).await.unwrap();
    sqlx::raw_sql(
        r#"
        INSERT INTO workers (id,name,kind,status,registered_at,last_seen_at,retired_at,node_id) VALUES
        (1,'mine','remote','retired','1970-01-01T00:00:00Z','1970-01-01T00:00:00Z','1970-01-01T00:00:00Z',9000001),
        (2,'other','remote','active','1970-01-01T00:00:00Z','1970-01-01T00:00:00Z',NULL,NULL);
        INSERT INTO jobs (id,kind,state,created_at,updated_at)
        VALUES (1,'workflow','open','1970-01-01T00:00:00Z','1970-01-01T00:00:00Z');
        INSERT INTO tickets (id,job_id,kind,state,payload,next_eligible_at,created_at,state_changed_at) VALUES
        (1,1,'remux','leased','{"rendered_payload":{"source_file_version_id":41,"source_storage_root_id":9000001,
            "media_dispatch":{"source":{"storage_root_id":9000001,"provider_relative_locator":"a/film.mkv"}}}}',
        '1970-01-01T00:00:00Z','1970-01-01T00:00:00Z','1970-01-01T00:00:00Z'),
        (2,1,'scan_library','leased','{"rendered_payload":{"scan_session_id":"6","source_storage_root_id":9000001}}',
        '1970-01-01T00:00:00Z','1970-01-01T00:00:00Z','1970-01-01T00:00:00Z');
        INSERT INTO leases (id,ticket_id,worker_id,state,acquired_at,expires_at,last_heartbeat_at,ttl_seconds) VALUES
        (1,1,1,'held','1970-01-01T00:00:00Z','1970-01-01T00:01:00Z','1970-01-01T00:00:00Z',60),
        (2,2,1,'held','1970-01-01T00:00:00Z','1970-01-01T00:01:00Z','1970-01-01T00:00:00Z',60);
        INSERT INTO tickets (id,job_id,kind,state,payload,next_eligible_at,created_at,state_changed_at)
        VALUES (3,1,'remux','leased','{}','1970-01-01T00:00:00Z','1970-01-01T00:00:00Z','1970-01-01T00:00:00Z');
        INSERT INTO leases (id,ticket_id,worker_id,state,acquired_at,expires_at,last_heartbeat_at,ttl_seconds)
        VALUES (3,3,2,'held','1970-01-01T00:00:00Z','1970-01-01T00:01:00Z','1970-01-01T00:00:00Z',60);
    "#,
    )
    .execute(&pool)
    .await
    .unwrap();
    Fixture {
        cp,
        pool,
        owner,
        _database: database,
    }
}

fn started(run_id: &str, lease: Option<u64>) -> NodeToolRun {
    NodeToolRun {
        worker_id: WorkerId(1),
        lease_id: lease.map(LeaseId),
        scan_path: None,
        report: ToolRunReport::Started(ToolRunStart {
            run_id: run_id.to_owned(),
            purpose: ToolRunPurpose::Remux,
            tool: MediaTool::Mkvmerge,
            tool_version: Some("v99".to_owned()),
            program: "mkvmerge".to_owned(),
            args: vec!["--output".to_owned(), "/out/film.mkv".to_owned()],
            cuda_visible_devices: Some("1".to_owned()),
            started_at: OffsetDateTime::UNIX_EPOCH,
        }),
    }
}

fn ended(run_id: &str, lease: Option<u64>, log_tail: String) -> NodeToolRun {
    NodeToolRun {
        report: ToolRunReport::Ended(ToolRunEnd {
            run_id: run_id.to_owned(),
            duration_ms: 8,
            exit_code: Some(0),
            signal: None,
            failure: None,
            log_tail,
        }),
        ..started(run_id, lease)
    }
}

impl Fixture {
    async fn send(&self, runs: Vec<NodeToolRun>) -> Result<usize, VoomError> {
        self.send_as(&self.owner.token, runs).await
    }

    async fn send_as(
        &self,
        token: &SecretString,
        runs: Vec<NodeToolRun>,
    ) -> Result<usize, VoomError> {
        let node_id = self.owner.node_id;
        self.cp
            .record_tool_runs(token, ToolRunBatch { node_id, runs })
            .await
            .map(|outcome| outcome.recorded)
    }

    async fn runs(&self, lease: u64) -> Vec<ToolRun> {
        let pool = StorePool::wrap(&self.pool);
        let mut tx = voom_store::tx::begin_read_only(&pool, "test: tool runs")
            .await
            .unwrap();
        self.cp
            .tool_runs()
            .list_for_lease_in_tx(&mut tx, LeaseId(lease))
            .await
            .unwrap()
    }

    async fn count(&self) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM tool_runs")
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn a_job_run_is_stored_once_with_its_file_and_result() {
    let fixture = fixture().await;
    let start = started("one", Some(1));
    let end = ended("one", Some(1), "ok".to_owned());

    assert_eq!(
        fixture
            .send(vec![start.clone(), end.clone()])
            .await
            .unwrap(),
        2
    );
    assert_eq!(fixture.send(vec![start, end]).await.unwrap(), 0);

    let runs = fixture.runs(1).await;
    assert_eq!(runs.len(), 1);
    assert_eq!(
        runs[0].subject,
        ToolRunSubject {
            lease: Some((LeaseId(1), TicketId(1))),
            scan_session_id: None,
            storage_root_id: Some(StorageRootId(9_000_001)),
            relative_path: Some("a/film.mkv".to_owned()),
            file_version_id: Some(FileVersionId(41)),
        }
    );
    assert_eq!(runs[0].command.purpose, "remux");
    assert_eq!(runs[0].command.args, ["--output", "/out/film.mkv"]);
    assert_eq!(runs[0].command.cuda_visible_devices.as_deref(), Some("1"));
    let result = runs[0].result.as_ref().unwrap();
    assert_eq!(
        (result.exit_code, result.log_tail.as_str()),
        (Some(0), "ok")
    );
    assert!(!runs[0].late);
}

#[tokio::test]
async fn a_scan_run_names_its_session_and_file_and_a_startup_check_names_neither() {
    let fixture = fixture().await;
    let mut scan = started("scan", Some(2));
    scan.scan_path = Some("b/new.mkv".to_owned());

    fixture
        .send(vec![scan, started("startup", None)])
        .await
        .unwrap();

    let runs = fixture.runs(2).await;
    let subject = &runs[0].subject;
    assert_eq!(subject.scan_session_id, Some(ScanSessionId(6)));
    assert_eq!(subject.storage_root_id, Some(StorageRootId(9_000_001)));
    assert_eq!(subject.relative_path.as_deref(), Some("b/new.mkv"));
    assert_eq!(runs[0].result, None);
    assert_eq!(fixture.count().await, 2);
}

#[tokio::test]
async fn a_report_after_the_lease_ended_is_stored_as_late_and_changes_nothing_else() {
    let fixture = fixture().await;
    fixture.send(vec![started("one", Some(1))]).await.unwrap();
    sqlx::query(
        "UPDATE leases SET state = 'expired', release_reason = 'issuer_lost', \
         released_at = '1970-01-01T00:01:00Z' WHERE id = 1",
    )
    .execute(&fixture.pool)
    .await
    .unwrap();

    fixture
        .send(vec![ended("one", Some(1), String::new())])
        .await
        .unwrap();

    let runs = fixture.runs(1).await;
    assert!(runs[0].late && runs[0].result.is_some());
    let states: (String, String) = sqlx::query_as(
        "SELECT l.state, t.state FROM leases l JOIN tickets t ON t.id = l.ticket_id WHERE l.id = 1",
    )
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(states, ("expired".to_owned(), "leased".to_owned()));
}

#[tokio::test]
async fn reports_that_are_not_the_nodes_own_are_refused_whole() {
    let fixture = fixture().await;
    let good = started("good", Some(1));
    let mut other_worker = started("other", None);
    other_worker.worker_id = WorkerId(2);
    for (name, bad) in [
        ("another node's worker", other_worker),
        ("another node's lease", started("other", Some(3))),
        ("an unknown lease", started("other", Some(99))),
        (
            "an oversized log",
            ended("good", Some(1), "x".repeat(MAX_TOOL_RUN_LOG_BYTES + 1)),
        ),
        ("an oversized id", started(&"x".repeat(65), None)),
        ("an empty id", started("", None)),
    ] {
        let refused = fixture.send(vec![good.clone(), bad]).await;
        // Any other error would make the agent send the batch again.
        assert!(
            matches!(
                refused,
                Err(VoomError::Conflict(_) | VoomError::NotFound(_) | VoomError::Config(_))
            ),
            "{name}: {refused:?}"
        );
        assert_eq!(fixture.count().await, 0, "{name}");
    }
    let refused = fixture
        .send_as(&SecretString::from("wrong".to_owned()), vec![good])
        .await;
    assert!(matches!(refused, Err(VoomError::Unauthorized(_))));
}
