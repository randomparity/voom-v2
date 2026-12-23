use super::*;

const T0: OffsetDateTime = OffsetDateTime::UNIX_EPOCH;

async fn pool() -> (StorePool, voom_test_support::TempDatabase) {
    let tmp = voom_test_support::TempDatabase::new().unwrap();
    let pool = crate::test_support::fresh_initialized_pool_at(tmp.path())
        .await
        .unwrap();
    (pool.into(), tmp)
}

fn run(run_id: &str, lease: u64) -> NewToolRun {
    NewToolRun {
        run_id: run_id.to_owned(),
        node_id: NodeId(3),
        worker_id: WorkerId(4),
        subject: ToolRunSubject {
            lease: Some((LeaseId(lease), TicketId(6))),
            scan_session_id: Some(ScanSessionId(7)),
            storage_root_id: Some(StorageRootId(8)),
            relative_path: Some("a/film.mkv".to_owned()),
            file_version_id: None,
        },
        command: ToolCommand {
            purpose: "probe".to_owned(),
            tool: "ffprobe".to_owned(),
            tool_version: Some("8.1.3".to_owned()),
            program: "/usr/bin/ffprobe".to_owned(),
            args: vec!["-i".to_owned(), "it's \"odd\"\n.mkv".to_owned()],
            cuda_visible_devices: None,
            started_at: T0,
        },
        late: false,
    }
}

fn ended(exit_code: i32) -> ToolRunResult {
    ToolRunResult {
        duration_ms: 12,
        exit_code: Some(exit_code),
        signal: None,
        failure: None,
        log_tail: "done".to_owned(),
    }
}

#[tokio::test]
async fn a_run_keeps_its_first_start_and_first_result() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteToolRunRepo::new(pool.clone());
    let mut tx = crate::tx::begin_read_then_write(&pool, "test")
        .await
        .unwrap();

    assert!(repo.start_in_tx(&mut tx, &run("one", 5)).await.unwrap());
    let stored = repo
        .list_for_lease_in_tx(&mut tx, LeaseId(5))
        .await
        .unwrap();
    assert_eq!(stored[0].result, None);
    assert_eq!(stored[0].command, run("one", 5).command);
    assert_eq!(stored[0].subject, run("one", 5).subject);

    let mut resent = run("one", 5);
    resent.command.program = "other".to_owned();
    assert!(!repo.start_in_tx(&mut tx, &resent).await.unwrap());
    let worker = WorkerId(4);
    assert!(
        !repo
            .finish_in_tx(&mut tx, "one", WorkerId(9), &ended(0), false)
            .await
            .unwrap(),
        "another worker cannot end the run"
    );
    assert!(
        repo.finish_in_tx(&mut tx, "one", worker, &ended(0), true)
            .await
            .unwrap()
    );
    assert!(
        !repo
            .finish_in_tx(&mut tx, "one", worker, &ended(1), false)
            .await
            .unwrap()
    );
    assert!(
        !repo
            .finish_in_tx(&mut tx, "unknown", worker, &ended(0), false)
            .await
            .unwrap()
    );

    let stored = repo
        .list_for_lease_in_tx(&mut tx, LeaseId(5))
        .await
        .unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].result, Some(ended(0)));
    assert_eq!(stored[0].command.program, "/usr/bin/ffprobe");
    assert!(stored[0].late);
}

#[tokio::test]
async fn runs_of_a_lease_are_listed_in_start_order_and_take_the_scanned_version() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteToolRunRepo::new(pool.clone());
    let mut tx = crate::tx::begin_read_then_write(&pool, "test")
        .await
        .unwrap();
    let mut other = run("other", 5);
    other.subject.relative_path = Some("b.mkv".to_owned());
    for run in [run("z", 5), other, run("elsewhere", 9)] {
        repo.start_in_tx(&mut tx, &run).await.unwrap();
    }

    repo.bind_scanned_file_in_tx(&mut tx, ScanSessionId(7), "a/film.mkv", FileVersionId(11))
        .await
        .unwrap();

    let stored = repo
        .list_for_lease_in_tx(&mut tx, LeaseId(5))
        .await
        .unwrap();
    let seen: Vec<_> = stored
        .iter()
        .map(|run| (run.run_id.as_str(), run.subject.file_version_id))
        .collect();
    assert_eq!(seen, [("z", Some(FileVersionId(11))), ("other", None)]);
}
